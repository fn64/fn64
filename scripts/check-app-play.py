#!/usr/bin/env python3
"""Cross-platform real-play scorecard runner for the release desktop app (fn64).

Runs a private scene list against the built release `fn64` / `fn64.exe` binary
via `--play-script` / `--play-report`, rejects disturbed hosts and occluded or
minimized windows, and compares emulation-thread time, active audio underruns,
HD/widescreen/native shares, and deterministic pin hashes against a baseline.

Usage:
  python3 scripts/check-app-play.py --self-test
  python3 scripts/check-app-play.py --scenes path/to/scenes.json --write-baseline base.json
  python3 scripts/check-app-play.py --scenes path/to/scenes.json --baseline base.json
"""

from __future__ import annotations

import argparse
import ctypes
import dataclasses
import json
import os
import platform
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

SCENES_SCHEMA_V1 = "fn64.app-play-scenes.v1"
BASELINE_SCHEMA_V1 = "fn64.app-play-baseline.v1"
REPORT_SCHEMA_V1 = "fn64.app-play-report.v1"
SUMMARY_SCHEMA_V1 = "fn64.app-play-check-summary.v1"

SCALE_TO_FLAG = {
    1: "1x",
    2: "2x",
    4: "4x",
    8: "8x",
}

REQUIRED_REPORT_KEYS = (
    "schema",
    "outcome",
    "engine_sha",
    "dirty",
    "platform",
    "gpu_backend",
    "engine_mode",
    "scale",
    "widescreen",
    "target_fields",
    "fields_run",
    "unique_presents",
    "submitted_presents",
    "window_visible_all_seconds",
    "occluded_fields",
    "occlusion_transitions",
    "emulation_ms",
    "wall_ms",
    "native_instructions",
    "play_native_share",
    "non_idle_native_share",
    "hd_fields",
    "hd_sd_switches",
    "ws_fields",
    "refusal_reasons",
    "audio_enabled",
    "audio_underrun_slots",
    "audio_underrun_ms",
    "audio_idle_silence_ms",
    "audio_active_underrun_slots",
    "pin_hashes",
)


@dataclasses.dataclass(frozen=True)
class Thresholds:
    max_emulation_slowdown_pct: float = 5.0
    emulation_abs_floor_ms: float = 0.15
    max_worst_fps_drop: float = 2.0
    max_audio_active_underrun_delta: int = 0
    max_audio_active_underrun_abs: int = 0
    max_hd_share_drop: float = 0.02
    max_hd_sd_switch_increase: int = 0
    max_ws_share_drop: float = 0.02
    max_native_share_drop: float = 0.01
    max_non_idle_native_share_drop: float = 0.01
    max_disturbed_wall_ms: float = 150.0
    max_load_ratio: float = 0.75

    def with_overrides(self, overrides: Mapping[str, Any] | None) -> "Thresholds":
        if not overrides:
            return self
        valid = {f.name for f in dataclasses.fields(self)}
        unknown = sorted(set(overrides) - valid)
        if unknown:
            raise ValueError(f"unknown threshold keys: {', '.join(unknown)}")
        data = dataclasses.asdict(self)
        for key, value in overrides.items():
            data[key] = value
        return Thresholds(**data)


@dataclasses.dataclass(frozen=True)
class SceneSpec:
    scene_id: str
    rom: Path
    play_script: Path
    fields: int | None = None
    pin_fields: tuple[int, ...] = ()
    engine_mode: str = "native"
    scale: int | None = None
    widescreen: str | None = None
    min_unique_presents: int = 1
    expected_gpu_backend: str | None = None
    allow_audio_disabled: bool = False
    extra_args: tuple[str, ...] = ()
    thresholds: Mapping[str, Any] = dataclasses.field(default_factory=dict)


def default_app_binary(repo_root: Path) -> Path:
    exe = "fn64.exe" if os.name == "nt" else "fn64"
    return repo_root / "target" / "release" / exe


def _windows_cpu_load_ratio(sample_secs: float = 0.2) -> float | None:
    if os.name != "nt":
        return None
    try:
        class FILETIME(ctypes.Structure):
            _fields_ = [
                ("dwLowDateTime", ctypes.c_uint32),
                ("dwHighDateTime", ctypes.c_uint32),
            ]

        def ft_to_int(ft: FILETIME) -> int:
            return (ft.dwHighDateTime << 32) | ft.dwLowDateTime

        def snapshot() -> tuple[int, int, int] | None:
            idle = FILETIME()
            kernel = FILETIME()
            user = FILETIME()
            ok = ctypes.windll.kernel32.GetSystemTimes(
                ctypes.byref(idle),
                ctypes.byref(kernel),
                ctypes.byref(user),
            )
            if not ok:
                return None
            return ft_to_int(idle), ft_to_int(kernel), ft_to_int(user)

        s1 = snapshot()
        if s1 is None:
            return None
        time.sleep(sample_secs)
        s2 = snapshot()
        if s2 is None:
            return None
        d_idle = s2[0] - s1[0]
        d_kernel = s2[1] - s1[1]
        d_user = s2[2] - s1[2]
        total = d_kernel + d_user
        if total <= 0:
            return 0.0
        busy = max(0, total - d_idle)
        return busy / total
    except Exception:
        return None


def sample_host_load_ratio() -> tuple[float | None, str]:
    """Return `(load_ratio, description)` across macOS, Linux, and Windows."""
    cpus = max(1, os.cpu_count() or 1)
    if hasattr(os, "getloadavg"):
        try:
            load1, load5, _ = os.getloadavg()
            ratio = load1 / float(cpus)
            return ratio, f"loadavg1={load1:.2f} loadavg5={load5:.2f} cpus={cpus} ratio={ratio:.2f}"
        except OSError:
            pass
    win_ratio = _windows_cpu_load_ratio()
    if win_ratio is not None:
        return win_ratio, f"windows_cpu_busy={win_ratio:.2f} cpus={cpus}"
    return None, f"host_load=unavailable cpus={cpus}"


def check_host_quiet(
    max_load_ratio: float,
    allow_busy_host: bool = False,
    sampler: Callable[[], tuple[float | None, str]] = sample_host_load_ratio,
) -> tuple[bool, str]:
    ratio, detail = sampler()
    if ratio is None:
        return True, detail
    if ratio > max_load_ratio and not allow_busy_host:
        return (
            False,
            f"host is busy/disturbed ({detail} > max_load_ratio={max_load_ratio:.2f}); "
            "close background work or pass --allow-busy-host only for non-gating exploration",
        )
    return True, detail


def _resolve_scene_path(raw: str, base_dir: Path, fallback_root: Path | None) -> Path:
    p = Path(raw)
    if p.is_absolute():
        return p
    candidate = (base_dir / p).resolve()
    if candidate.exists() or fallback_root is None:
        return candidate
    alt = (fallback_root / p).resolve()
    return alt if alt.exists() else candidate


def load_scenes(
    path: Path,
    rom_dir: Path | None = None,
    script_dir: Path | None = None,
) -> list[SceneSpec]:
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"{path}: expected top-level JSON object")
    if raw.get("schema") != SCENES_SCHEMA_V1:
        raise ValueError(
            f"{path}: expected schema {SCENES_SCHEMA_V1!r}, got {raw.get('schema')!r}"
        )
    entries = raw.get("scenes")
    if not isinstance(entries, list) or not entries:
        raise ValueError(f"{path}: `scenes` must be a non-empty list")

    base_dir = path.parent.resolve()
    seen_ids: set[str] = set()
    scenes: list[SceneSpec] = []
    for idx, item in enumerate(entries):
        if not isinstance(item, dict):
            raise ValueError(f"{path}: scene[{idx}] must be an object")
        scene_id = item.get("id")
        if not isinstance(scene_id, str) or not scene_id.strip():
            raise ValueError(f"{path}: scene[{idx}] missing non-empty string `id`")
        if scene_id in seen_ids:
            raise ValueError(f"{path}: duplicate scene id {scene_id!r}")
        seen_ids.add(scene_id)

        rom_raw = item.get("rom")
        script_raw = item.get("play_script")
        if not isinstance(rom_raw, str) or not rom_raw:
            raise ValueError(f"{path}: scene {scene_id!r} missing string `rom`")
        if not isinstance(script_raw, str) or not script_raw:
            raise ValueError(f"{path}: scene {scene_id!r} missing string `play_script`")

        fields = item.get("fields")
        if fields is not None and (not isinstance(fields, int) or isinstance(fields, bool) or fields < 1):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `fields`: {fields!r}")

        pin_raw = item.get("pin_fields", [])
        if not isinstance(pin_raw, list) or any(
            not isinstance(f, int) or isinstance(f, bool) or f < 1 for f in pin_raw
        ):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `pin_fields`: {pin_raw!r}")

        engine_mode = item.get("engine_mode", "native")
        if engine_mode not in ("native", "dynamic"):
            raise ValueError(
                f"{path}: scene {scene_id!r} `engine_mode` must be 'native' or 'dynamic'"
            )

        scale = item.get("scale")
        if scale is not None and scale not in SCALE_TO_FLAG:
            raise ValueError(
                f"{path}: scene {scene_id!r} `scale` must be one of {sorted(SCALE_TO_FLAG)}"
            )

        widescreen = item.get("widescreen")
        if widescreen is not None and widescreen not in ("classic", "16:9", "21:9"):
            raise ValueError(
                f"{path}: scene {scene_id!r} `widescreen` must be 'classic', '16:9', or '21:9'"
            )

        min_unique = item.get("min_unique_presents", 1)
        if not isinstance(min_unique, int) or isinstance(min_unique, bool) or min_unique < 0:
            raise ValueError(f"{path}: scene {scene_id!r} invalid `min_unique_presents`")

        expected_backend = item.get("expected_gpu_backend")
        if expected_backend is not None and not isinstance(expected_backend, str):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `expected_gpu_backend`")

        extra_args_raw = item.get("extra_args", [])
        if not isinstance(extra_args_raw, list) or any(not isinstance(a, str) for a in extra_args_raw):
            raise ValueError(f"{path}: scene {scene_id!r} `extra_args` must be a list of strings")

        thresholds_raw = item.get("thresholds", {})
        if not isinstance(thresholds_raw, dict):
            raise ValueError(f"{path}: scene {scene_id!r} `thresholds` must be an object")

        scenes.append(
            SceneSpec(
                scene_id=scene_id,
                rom=_resolve_scene_path(rom_raw, base_dir, rom_dir),
                play_script=_resolve_scene_path(script_raw, base_dir, script_dir),
                fields=fields,
                pin_fields=tuple(pin_raw),
                engine_mode=engine_mode,
                scale=scale,
                widescreen=widescreen,
                min_unique_presents=min_unique,
                expected_gpu_backend=expected_backend,
                allow_audio_disabled=bool(item.get("allow_audio_disabled", False)),
                extra_args=tuple(extra_args_raw),
                thresholds=dict(thresholds_raw),
            )
        )
    return scenes


def build_app_command(
    app_cmd: Sequence[str],
    scene: SceneSpec,
    report_path: Path,
    profile_dir: Path | None,
) -> list[str]:
    cmd = list(app_cmd)
    cmd.extend(["--rom", str(scene.rom)])
    cmd.extend(["--play-script", str(scene.play_script)])
    cmd.extend(["--play-report", str(report_path)])
    if scene.fields is not None:
        cmd.extend(["--fields", str(scene.fields)])
    if scene.pin_fields:
        cmd.extend(["--play-pin-fields", ",".join(str(f) for f in scene.pin_fields)])
    if scene.scale is not None:
        cmd.extend(["--render-scale", SCALE_TO_FLAG[scene.scale]])
    if scene.widescreen is not None:
        cmd.extend(["--widescreen-mode", scene.widescreen])
    if scene.engine_mode == "dynamic":
        cmd.append("--no-native")
    if profile_dir is not None:
        cmd.extend(["--profile-dir", str(profile_dir)])
    cmd.extend(scene.extra_args)
    return cmd


def validate_report(
    report: Mapping[str, Any],
    scene: SceneSpec,
    thresholds: Thresholds,
    require_clean: bool = False,
    allow_no_audio: bool = False,
) -> list[str]:
    """Validate structural integrity, visibility, cleanliness, and host steadiness."""
    failures: list[str] = []
    missing = [key for key in REQUIRED_REPORT_KEYS if key not in report]
    if missing:
        return [f"report missing required keys: {', '.join(missing)}"]

    if report["schema"] != REPORT_SCHEMA_V1:
        failures.append(
            f"unexpected report schema {report['schema']!r} (expected {REPORT_SCHEMA_V1!r})"
        )
    if report["outcome"] != "completed":
        failures.append(f"run did not complete cleanly: outcome={report['outcome']!r}")

    target_fields = int(report["target_fields"])
    fields_run = int(report["fields_run"])
    if fields_run <= 0 or fields_run < target_fields:
        failures.append(f"incomplete field count: fields_run={fields_run} < target_fields={target_fields}")
    if scene.fields is not None and fields_run != scene.fields:
        failures.append(f"fields_run={fields_run} != requested scene fields={scene.fields}")

    # Occluded, hidden, or minimized runs are invalid measurements and must be discarded.
    if report["window_visible_all_seconds"] is not True:
        failures.append(
            "run discarded: window_visible_all_seconds is false "
            f"(occluded_fields={report['occluded_fields']}, "
            f"occlusion_transitions={report['occlusion_transitions']}, "
            f"submitted_presents={report['submitted_presents']})"
        )
    elif int(report["occluded_fields"]) > 0 or int(report["occlusion_transitions"]) > 0:
        failures.append(
            "run discarded: non-zero occlusion counters "
            f"(occluded_fields={report['occluded_fields']}, "
            f"occlusion_transitions={report['occlusion_transitions']})"
        )

    if int(report["submitted_presents"]) < 1:
        failures.append("run discarded: submitted_presents=0 (window never presented)")
    if int(report["unique_presents"]) < scene.min_unique_presents:
        failures.append(
            f"unique_presents={report['unique_presents']} < min_unique_presents={scene.min_unique_presents}"
        )

    if require_clean and report["dirty"] is not False:
        failures.append(f"build is dirty (engine_sha={report['engine_sha']!r}, dirty={report['dirty']!r})")

    if report["engine_mode"] != scene.engine_mode:
        failures.append(
            f"engine_mode mismatch: got {report['engine_mode']!r}, expected {scene.engine_mode!r}"
        )
    if scene.scale is not None and int(report["scale"]) != scene.scale:
        failures.append(f"scale mismatch: got {report['scale']}x, expected {scene.scale}x")
    if scene.widescreen is not None and report["widescreen"] != scene.widescreen:
        failures.append(
            f"widescreen mismatch: got {report['widescreen']!r}, expected {scene.widescreen!r}"
        )
    if (
        scene.expected_gpu_backend is not None
        and str(report["gpu_backend"]).lower() != scene.expected_gpu_backend.lower()
    ):
        failures.append(
            f"gpu_backend mismatch: got {report['gpu_backend']!r}, expected {scene.expected_gpu_backend!r}"
        )

    if not allow_no_audio and not scene.allow_audio_disabled and report["audio_enabled"] is not True:
        failures.append("audio_enabled is false (real-play scorecard requires live audio unless allowed)")

    # Validate nested timing dicts and detect disturbed wall-clock stalls
    # (e.g. OS sleep / App Nap / window drag causing a huge wall gap unrelated to emulation cost).
    emu = report.get("emulation_ms")
    wall = report.get("wall_ms")
    if not isinstance(emu, Mapping) or not all(k in emu for k in ("p50", "p95", "max", "mean")):
        failures.append("malformed emulation_ms object")
    if not isinstance(wall, Mapping) or not all(
        k in wall for k in ("p50", "p95", "max", "worst_second_fps")
    ):
        failures.append("malformed wall_ms object")
    if isinstance(emu, Mapping) and isinstance(wall, Mapping):
        wall_max = float(wall["max"])
        emu_max = float(emu["max"])
        if wall_max > thresholds.max_disturbed_wall_ms and emu_max < wall_max * 0.5:
            failures.append(
                f"disturbed run detected: wall_ms.max={wall_max:.2f}ms exceeded "
                f"{thresholds.max_disturbed_wall_ms:.1f}ms while emulation_ms.max={emu_max:.2f}ms"
            )

    # Check requested pin fields are materialized and non-null.
    pins = report.get("pin_hashes")
    if not isinstance(pins, Mapping):
        failures.append("malformed pin_hashes map")
    else:
        for pin in scene.pin_fields:
            key = str(pin)
            if not pins.get(key):
                failures.append(f"missing deterministic pin hash for field {key}")

    return failures


def compare_against_baseline(
    actual: Mapping[str, Any],
    baseline: Mapping[str, Any] | None,
    thresholds: Thresholds,
) -> list[str]:
    """Compare one valid play report against its baseline (or absolute audio gates)."""
    failures: list[str] = []

    actual_active_audio = int(actual["audio_active_underrun_slots"])
    if baseline is None:
        if actual_active_audio > thresholds.max_audio_active_underrun_abs:
            failures.append(
                f"audio_active_underrun_slots={actual_active_audio} exceeded absolute ceiling "
                f"{thresholds.max_audio_active_underrun_abs} "
                f"(audio_underrun_slots={actual['audio_underrun_slots']}, "
                f"audio_idle_silence_ms={actual['audio_idle_silence_ms']})"
            )
        return failures

    # 1. Emulation-thread timing regression check (`p50`, `p95`, `mean`).
    actual_emu = actual["emulation_ms"]
    base_emu = baseline["emulation_ms"]
    for stat in ("p50", "p95", "mean"):
        a_val = float(actual_emu[stat])
        b_val = float(base_emu[stat])
        if b_val <= 0.0:
            continue
        limit = b_val * (1.0 + thresholds.max_emulation_slowdown_pct / 100.0)
        delta = a_val - b_val
        if a_val > limit and delta > thresholds.emulation_abs_floor_ms:
            pct = (delta / b_val) * 100.0
            failures.append(
                f"emulation_ms.{stat} regressed: {a_val:.3f}ms vs baseline {b_val:.3f}ms "
                f"(+{pct:.1f}%, limit +{thresholds.max_emulation_slowdown_pct:.1f}%)"
            )

    # 2. Worst-second FPS regression check.
    a_fps = float(actual["wall_ms"]["worst_second_fps"])
    b_fps = float(baseline["wall_ms"]["worst_second_fps"])
    if b_fps > 0.0 and a_fps < b_fps - thresholds.max_worst_fps_drop:
        failures.append(
            f"wall_ms.worst_second_fps regressed: {a_fps:.2f} vs baseline {b_fps:.2f} "
            f"(drop {b_fps - a_fps:.2f} > {thresholds.max_worst_fps_drop:.2f})"
        )

    # 3. Active audio underruns (idle AI silence gaps are explicitly excluded).
    base_active_audio = int(baseline.get("audio_active_underrun_slots", 0))
    if actual_active_audio > base_active_audio + thresholds.max_audio_active_underrun_delta:
        failures.append(
            f"audio_active_underrun_slots regressed: {actual_active_audio} vs baseline "
            f"{base_active_audio} (allowed +{thresholds.max_audio_active_underrun_delta}; "
            f"total_underrun_slots={actual['audio_underrun_slots']}, "
            f"audio_idle_silence_ms={actual['audio_idle_silence_ms']})"
        )

    # 4. HD share & HD<->SD switch stability.
    a_fields = max(1, int(actual["fields_run"]))
    b_fields = max(1, int(baseline["fields_run"]))
    a_hd_share = int(actual["hd_fields"]) / a_fields
    b_hd_share = int(baseline["hd_fields"]) / b_fields
    if a_hd_share < b_hd_share - thresholds.max_hd_share_drop:
        failures.append(
            f"hd_share dropped: {a_hd_share:.4f} ({actual['hd_fields']}/{a_fields}) "
            f"vs baseline {b_hd_share:.4f} ({baseline['hd_fields']}/{b_fields}, "
            f"max drop {thresholds.max_hd_share_drop:.4f})"
        )
    a_switches = int(actual["hd_sd_switches"])
    b_switches = int(baseline["hd_sd_switches"])
    if a_switches > b_switches + thresholds.max_hd_sd_switch_increase:
        failures.append(
            f"hd_sd_switches increased: {a_switches} vs baseline {b_switches} "
            f"(allowed +{thresholds.max_hd_sd_switch_increase})"
        )

    # 5. Widescreen share stability.
    a_ws_share = int(actual["ws_fields"]) / a_fields
    b_ws_share = int(baseline["ws_fields"]) / b_fields
    if a_ws_share < b_ws_share - thresholds.max_ws_share_drop:
        failures.append(
            f"ws_share dropped: {a_ws_share:.4f} ({actual['ws_fields']}/{a_fields}) "
            f"vs baseline {b_ws_share:.4f} ({baseline['ws_fields']}/{b_fields}, "
            f"max drop {thresholds.max_ws_share_drop:.4f})"
        )

    # 6. Native instruction share stability.
    a_play_native = float(actual["play_native_share"])
    b_play_native = float(baseline["play_native_share"])
    if a_play_native < b_play_native - thresholds.max_native_share_drop:
        failures.append(
            f"play_native_share dropped: {a_play_native:.4f} vs baseline {b_play_native:.4f} "
            f"(max drop {thresholds.max_native_share_drop:.4f})"
        )
    a_non_idle_native = float(actual["non_idle_native_share"])
    b_non_idle_native = float(baseline["non_idle_native_share"])
    if a_non_idle_native < b_non_idle_native - thresholds.max_non_idle_native_share_drop:
        failures.append(
            f"non_idle_native_share dropped: {a_non_idle_native:.4f} vs baseline "
            f"{b_non_idle_native:.4f} (max drop {thresholds.max_non_idle_native_share_drop:.4f})"
        )

    # 7. Deterministic picture hashes at pinned fields.
    base_pins = baseline.get("pin_hashes") or {}
    actual_pins = actual.get("pin_hashes") or {}
    for field_key, expected_hash in sorted(base_pins.items()):
        if expected_hash is None:
            continue
        got_hash = actual_pins.get(field_key)
        if got_hash != expected_hash:
            failures.append(
                f"pin_hashes[{field_key}] mismatch: got {got_hash!r}, baseline {expected_hash!r}"
            )

    return failures


def extract_baseline_entry(report: Mapping[str, Any]) -> dict[str, Any]:
    return {
        "engine_mode": report["engine_mode"],
        "scale": report["scale"],
        "widescreen": report["widescreen"],
        "fields_run": report["fields_run"],
        "unique_presents": report["unique_presents"],
        "emulation_ms": report["emulation_ms"],
        "wall_ms": report["wall_ms"],
        "native_instructions": report["native_instructions"],
        "play_native_share": report["play_native_share"],
        "non_idle_native_share": report["non_idle_native_share"],
        "hd_fields": report["hd_fields"],
        "hd_sd_switches": report["hd_sd_switches"],
        "ws_fields": report["ws_fields"],
        "audio_active_underrun_slots": report["audio_active_underrun_slots"],
        "audio_underrun_slots": report["audio_underrun_slots"],
        "audio_idle_silence_ms": report["audio_idle_silence_ms"],
        "pin_hashes": report["pin_hashes"],
    }


def load_baseline(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.get("schema") != BASELINE_SCHEMA_V1:
        raise ValueError(f"{path}: expected baseline schema {BASELINE_SCHEMA_V1!r}")
    if not isinstance(data.get("scenes"), dict):
        raise ValueError(f"{path}: baseline missing `scenes` map")
    return data


def run_suite(
    app_cmd: Sequence[str],
    scenes: Sequence[SceneSpec],
    thresholds: Thresholds,
    baseline_data: Mapping[str, Any] | None = None,
    reports_dir: Path | None = None,
    profile_dir: Path | None = None,
    require_clean: bool = False,
    allow_busy_host: bool = False,
    allow_no_audio: bool = False,
    timeout_secs: float = 300.0,
    host_sampler: Callable[[], tuple[float | None, str]] = sample_host_load_ratio,
) -> tuple[bool, dict[str, Any]]:
    quiet_ok, quiet_detail = check_host_quiet(
        thresholds.max_load_ratio,
        allow_busy_host=allow_busy_host,
        sampler=host_sampler,
    )
    if not quiet_ok:
        return (
            False,
            {
                "schema": SUMMARY_SCHEMA_V1,
                "status": "disturbed_host",
                "host_check": quiet_detail,
                "scenes": [],
                "failures": [quiet_detail],
            },
        )

    temp_reports: tempfile.TemporaryDirectory[str] | None = None
    if reports_dir is None:
        temp_reports = tempfile.TemporaryDirectory(prefix="fn64-app-play-")
        out_dir = Path(temp_reports.name)
    else:
        reports_dir.mkdir(parents=True, exist_ok=True)
        out_dir = reports_dir

    baseline_scenes = baseline_data.get("scenes", {}) if baseline_data else {}
    all_failures: list[str] = []
    scene_results: list[dict[str, Any]] = []
    raw_reports: dict[str, dict[str, Any]] = {}

    try:
        for scene in scenes:
            scene_thresholds = thresholds.with_overrides(scene.thresholds)
            report_path = out_dir / f"{scene.scene_id}.report.json"
            if report_path.exists():
                report_path.unlink()

            temp_profile: tempfile.TemporaryDirectory[str] | None = None
            effective_profile = profile_dir
            if effective_profile is None and scene.engine_mode == "dynamic":
                temp_profile = tempfile.TemporaryDirectory(prefix=f"fn64-prof-{scene.scene_id}-")
                effective_profile = Path(temp_profile.name)

            try:
                cmd = build_app_command(app_cmd, scene, report_path, effective_profile)
                started = time.monotonic()
                proc = subprocess.run(
                    cmd,
                    capture_output=True,
                    text=True,
                    timeout=timeout_secs,
                    check=False,
                )
                elapsed = round(time.monotonic() - started, 3)
            except subprocess.TimeoutExpired:
                msg = f"{scene.scene_id}: app timed out after {timeout_secs:.1f}s"
                all_failures.append(msg)
                scene_results.append({"id": scene.scene_id, "status": "timeout", "failures": [msg]})
                continue
            finally:
                if temp_profile is not None:
                    temp_profile.cleanup()

            post_quiet_ok, post_quiet_detail = check_host_quiet(
                scene_thresholds.max_load_ratio,
                allow_busy_host=allow_busy_host,
                sampler=host_sampler,
            )

            scene_failures: list[str] = []
            if not post_quiet_ok:
                scene_failures.append(f"post-run {post_quiet_detail}")
            if proc.returncode != 0:
                stderr_tail = (proc.stderr or "").strip().splitlines()[-4:]
                scene_failures.append(
                    f"app exited with status {proc.returncode}"
                    + (f" ({' | '.join(stderr_tail)})" if stderr_tail else "")
                )

            report_obj: dict[str, Any] | None = None
            if not report_path.is_file():
                scene_failures.append(f"missing play report at {report_path}")
            else:
                try:
                    report_obj = json.loads(report_path.read_text(encoding="utf-8"))
                except Exception as exc:
                    scene_failures.append(f"unreadable JSON report {report_path}: {exc}")

            if report_obj is not None:
                raw_reports[scene.scene_id] = report_obj
                scene_failures.extend(
                    validate_report(
                        report_obj,
                        scene,
                        scene_thresholds,
                        require_clean=require_clean,
                        allow_no_audio=allow_no_audio,
                    )
                )
                base_entry = baseline_scenes.get(scene.scene_id)
                if baseline_data is not None and base_entry is None:
                    scene_failures.append(
                        f"scene {scene.scene_id!r} absent from baseline (refresh baseline or remove scene)"
                    )
                elif not scene_failures:
                    scene_failures.extend(
                        compare_against_baseline(report_obj, base_entry, scene_thresholds)
                    )

            for f in scene_failures:
                all_failures.append(f"{scene.scene_id}: {f}")

            scene_results.append(
                {
                    "id": scene.scene_id,
                    "status": "pass" if not scene_failures else "fail",
                    "elapsed_secs": elapsed,
                    "report_path": str(report_path) if reports_dir is not None else None,
                    "report": report_obj,
                    "failures": scene_failures,
                }
            )
    finally:
        if temp_reports is not None:
            temp_reports.cleanup()

    summary = {
        "schema": SUMMARY_SCHEMA_V1,
        "status": "pass" if not all_failures else "fail",
        "host_check": quiet_detail,
        "platform": platform.system().lower(),
        "scenes": scene_results,
        "failures": all_failures,
        "_raw_reports": raw_reports,
    }
    return (not all_failures), summary


def write_baseline_file(path: Path, raw_reports: Mapping[str, Mapping[str, Any]]) -> None:
    if not raw_reports:
        raise ValueError("cannot write empty baseline")
    first = next(iter(raw_reports.values()))
    payload = {
        "schema": BASELINE_SCHEMA_V1,
        "platform": first["platform"],
        "gpu_backend": first["gpu_backend"],
        "engine_sha": first["engine_sha"],
        "scenes": {sid: extract_baseline_entry(rep) for sid, rep in sorted(raw_reports.items())},
    }
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + f".tmp.{os.getpid()}")
    tmp.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def _synthetic_report(**overrides: Any) -> dict[str, Any]:
    base: dict[str, Any] = {
        "schema": REPORT_SCHEMA_V1,
        "outcome": "completed",
        "engine_sha": "a" * 40,
        "dirty": False,
        "build_stamped": True,
        "platform": "macos",
        "arch": "aarch64",
        "gpu_backend": "metal",
        "gpu_adapter": "Synthetic GPU",
        "active_renderer": "wgpu",
        "engine_mode": "native",
        "execution_lane": "native-overlays",
        "rom_sha256": "b" * 64,
        "play_script_sha256": "c" * 64,
        "input_provenance": "stamped script",
        "scale": 4,
        "widescreen": "16:9",
        "target_fields": 300,
        "fields_run": 300,
        "unique_presents": 180,
        "submitted_presents": 300,
        "window_visible_all_seconds": True,
        "occluded_fields": 0,
        "occlusion_transitions": 0,
        "emulation_ms": {"p50": 4.0, "p95": 5.5, "max": 7.0, "mean": 4.2},
        "wall_ms": {"p50": 16.67, "p95": 17.2, "max": 18.5, "worst_second_fps": 59.8},
        "canonical_instructions": 1_000_000,
        "native_instructions": 920_000,
        "dynamic_instructions": 30_000,
        "idle_instructions": 50_000,
        "non_idle_instructions": 950_000,
        "play_native_share": 0.92,
        "non_idle_native_share": 0.968421,
        "native_by_origin": {"proven_resident": 700_000, "proven_overlay": 220_000},
        "hd_fields": 292,
        "hd_sd_switches": 1,
        "ws_fields": 292,
        "refusal_reasons": {},
        "audio_enabled": True,
        "audio_stream_hz": 48_000,
        "audio_callbacks": 400,
        "audio_underrun_slots": 0,
        "audio_underrun_ms": 0.0,
        "audio_idle_silence_ms": 20.0,
        "audio_active_underrun_slots": 0,
        "audio_idle_underrun_slots": 0,
        "audio_contention_slots": 0,
        "audio_dropped_slots": 0,
        "pin_hashes": {"60": "1111222233334444", "180": "5555666677778888"},
    }
    base.update(overrides)
    return base


def run_self_test() -> int:
    """Prove clean runs pass and every planted regression/disturbance fails loudly."""
    thresholds = Thresholds()
    with tempfile.TemporaryDirectory(prefix="fn64-check-app-play-selftest-") as td:
        root = Path(td)
        rom_path = root / "synthetic.z64"
        rom_path.write_bytes(b"\x80\x37\x12\x40" + b"\x00" * 60)
        script_path = root / "synthetic.play.json"
        script_path.write_text(json.dumps([[0, 0, 0]] * 300), encoding="utf-8")

        scenes_path = root / "scenes.json"
        scenes_path.write_text(
            json.dumps(
                {
                    "schema": SCENES_SCHEMA_V1,
                    "scenes": [
                        {
                            "id": "synthetic_hd_ws",
                            "rom": "synthetic.z64",
                            "play_script": "synthetic.play.json",
                            "fields": 300,
                            "pin_fields": [60, 180],
                            "engine_mode": "native",
                            "scale": 4,
                            "widescreen": "16:9",
                            "expected_gpu_backend": "metal",
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )
        scenes = load_scenes(scenes_path)
        assert len(scenes) == 1
        scene = scenes[0]

        # Build a cross-platform mock app binary driven via sys.executable.
        mock_app = root / "mock_app.py"
        mock_payload_file = root / "mock_payload.json"
        mock_argv_log = root / "mock_argv.json"
        mock_app.write_text(
            "import json, sys\n"
            "from pathlib import Path\n"
            "args = sys.argv[1:]\n"
            f"Path({str(mock_argv_log)!r}).write_text(json.dumps(args), encoding='utf-8')\n"
            "idx = args.index('--play-report')\n"
            "report_path = Path(args[idx + 1])\n"
            f"payload = Path({str(mock_payload_file)!r}).read_text(encoding='utf-8')\n"
            "report_path.parent.mkdir(parents=True, exist_ok=True)\n"
            "report_path.write_text(payload, encoding='utf-8')\n",
            encoding="utf-8",
        )
        app_cmd = [sys.executable, str(mock_app)]
        quiet_sampler = lambda: (0.20, "synthetic_quiet ratio=0.20")
        busy_sampler = lambda: (1.50, "synthetic_busy ratio=1.50")

        # 1. Clean baseline write + pass check (including benign idle AI silence increase!).
        clean = _synthetic_report()
        mock_payload_file.write_text(json.dumps(clean), encoding="utf-8")
        ok, summary = run_suite(
            app_cmd,
            scenes,
            thresholds,
            require_clean=True,
            host_sampler=quiet_sampler,
        )
        assert ok, f"clean baseline run failed unexpectedly: {summary['failures']}"
        recorded_argv = json.loads(mock_argv_log.read_text(encoding="utf-8"))
        for expected_flag in (
            "--rom",
            "--play-script",
            "--play-report",
            "--fields",
            "300",
            "--play-pin-fields",
            "60,180",
            "--render-scale",
            "4x",
            "--widescreen-mode",
            "16:9",
        ):
            assert expected_flag in recorded_argv, f"missing CLI flag {expected_flag}: {recorded_argv}"
        assert "--no-native" not in recorded_argv

        baseline_path = root / "baseline.json"
        write_baseline_file(baseline_path, summary["_raw_reports"])
        baseline = load_baseline(baseline_path)

        # Idle AI silence gap with 0 active underruns MUST PASS (never falsely fails).
        idle_gap_report = _synthetic_report(
            audio_idle_silence_ms=250.0,
            audio_underrun_slots=64,
            audio_idle_underrun_slots=64,
            audio_active_underrun_slots=0,
        )
        mock_payload_file.write_text(json.dumps(idle_gap_report), encoding="utf-8")
        ok, summary = run_suite(
            app_cmd,
            scenes,
            thresholds,
            baseline_data=baseline,
            require_clean=True,
            host_sampler=quiet_sampler,
        )
        assert ok, f"idle-silence run should pass with 0 active underruns: {summary['failures']}"

        # 2. Planted regressions & invalid/disturbed runs MUST ALL FAIL LOUDLY.
        planted_cases: list[tuple[str, dict[str, Any], Callable[[], tuple[float | None, str]], str]] = [
            (
                "planted_10pct_slowdown",
                _synthetic_report(
                    emulation_ms={"p50": 4.40, "p95": 6.05, "max": 7.70, "mean": 4.62}
                ),
                quiet_sampler,
                "emulation_ms.p50 regressed",
            ),
            (
                "planted_active_audio_underrun",
                _synthetic_report(
                    audio_underrun_slots=64,
                    audio_underrun_ms=0.667,
                    audio_active_underrun_slots=64,
                ),
                quiet_sampler,
                "audio_active_underrun_slots regressed",
            ),
            (
                "planted_hd_drop",
                _synthetic_report(hd_fields=240),
                quiet_sampler,
                "hd_share dropped",
            ),
            (
                "planted_hd_sd_switch_spike",
                _synthetic_report(hd_sd_switches=5),
                quiet_sampler,
                "hd_sd_switches increased",
            ),
            (
                "planted_widescreen_drop",
                _synthetic_report(ws_fields=240),
                quiet_sampler,
                "ws_share dropped",
            ),
            (
                "planted_native_share_drop",
                _synthetic_report(non_idle_native_share=0.88),
                quiet_sampler,
                "non_idle_native_share dropped",
            ),
            (
                "planted_occluded_window",
                _synthetic_report(
                    window_visible_all_seconds=False,
                    occluded_fields=12,
                    occlusion_transitions=2,
                ),
                quiet_sampler,
                "window_visible_all_seconds is false",
            ),
            (
                "planted_disturbed_busy_host",
                _synthetic_report(),
                busy_sampler,
                "host is busy/disturbed",
            ),
            (
                "planted_disturbed_wall_stall",
                _synthetic_report(
                    wall_ms={"p50": 16.67, "p95": 17.5, "max": 260.0, "worst_second_fps": 59.5}
                ),
                quiet_sampler,
                "disturbed run detected",
            ),
            (
                "planted_pin_hash_drift",
                _synthetic_report(
                    pin_hashes={"60": "deadbeefcafebabe", "180": "5555666677778888"}
                ),
                quiet_sampler,
                "pin_hashes[60] mismatch",
            ),
            (
                "planted_engine_mode_mismatch",
                _synthetic_report(engine_mode="dynamic"),
                quiet_sampler,
                "engine_mode mismatch",
            ),
            (
                "planted_dirty_build",
                _synthetic_report(dirty=True),
                quiet_sampler,
                "build is dirty",
            ),
        ]

        for name, payload, sampler, expected_substring in planted_cases:
            mock_payload_file.write_text(json.dumps(payload), encoding="utf-8")
            ok, summary = run_suite(
                app_cmd,
                scenes,
                thresholds,
                baseline_data=baseline,
                require_clean=True,
                host_sampler=sampler,
            )
            assert not ok, f"self-test case {name} unexpectedly passed!"
            joined = " ; ".join(summary["failures"])
            assert expected_substring in joined, (
                f"self-test case {name} failed with wrong reason: expected {expected_substring!r} in {joined!r}"
            )
            print(f"[self-test] PASS (caught {name}): {summary['failures'][0]}")

    print(
        f"[check-app-play] self-test passed (clean + idle-silence-pass + "
        f"{len(planted_cases)} planted regressions/disturbances caught loudly)"
    )
    return 0


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run real release desktop app play-script scorecards and check against a baseline."
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in planted-regression and disturbed-run self-tests and exit.",
    )
    parser.add_argument(
        "--bin",
        type=Path,
        default=None,
        help="Path to the built release fn64 binary (default: target/release/fn64[.exe]).",
    )
    parser.add_argument(
        "--scenes",
        type=Path,
        default=None,
        help="Path to private scene list JSON (schema fn64.app-play-scenes.v1).",
    )
    parser.add_argument(
        "--rom-dir",
        type=Path,
        default=None,
        help="Optional fallback directory for relative ROM paths in the scene list.",
    )
    parser.add_argument(
        "--script-dir",
        type=Path,
        default=None,
        help="Optional fallback directory for relative play-script paths in the scene list.",
    )
    parser.add_argument(
        "--profile-dir",
        type=Path,
        default=None,
        help="Optional fn64 --profile-dir (needed for native mode when AOT builds live in a specific profile).",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=None,
        help="Baseline JSON file (fn64.app-play-baseline.v1) to compare results against.",
    )
    parser.add_argument(
        "--write-baseline",
        type=Path,
        default=None,
        help="Write/update a baseline JSON file when all scenes pass validation.",
    )
    parser.add_argument(
        "--reports-dir",
        type=Path,
        default=None,
        help="Directory to retain per-scene raw play reports.",
    )
    parser.add_argument(
        "--summary-out",
        type=Path,
        default=None,
        help="Optional path to write the machine-readable check summary JSON.",
    )
    parser.add_argument(
        "--require-clean",
        action="store_true",
        help="Reject reports whose build reports dirty=true.",
    )
    parser.add_argument(
        "--allow-busy-host",
        action="store_true",
        help="Allow running even when host load exceeds --max-load-ratio.",
    )
    parser.add_argument(
        "--allow-no-audio",
        action="store_true",
        help="Allow scenes whose report has audio_enabled=false.",
    )
    parser.add_argument(
        "--max-load-ratio",
        type=float,
        default=Thresholds.max_load_ratio,
        help="Maximum host CPU load ratio (load1/cpus or Windows busy fraction) for a quiet host.",
    )
    parser.add_argument(
        "--max-slowdown-pct",
        type=float,
        default=Thresholds.max_emulation_slowdown_pct,
        help="Maximum allowed emulation_ms slowdown percentage over baseline (default: 5.0).",
    )
    parser.add_argument(
        "--max-hd-drop",
        type=float,
        default=Thresholds.max_hd_share_drop,
        help="Maximum allowed HD field share drop vs baseline (default: 0.02).",
    )
    parser.add_argument(
        "--max-ws-drop",
        type=float,
        default=Thresholds.max_ws_share_drop,
        help="Maximum allowed widescreen field share drop vs baseline (default: 0.02).",
    )
    parser.add_argument(
        "--max-native-drop",
        type=float,
        default=Thresholds.max_native_share_drop,
        help="Maximum allowed native share drop vs baseline (default: 0.01).",
    )
    parser.add_argument(
        "--timeout-secs",
        type=float,
        default=300.0,
        help="Per-scene subprocess timeout in seconds (default: 300).",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()

    if args.scenes is None:
        print("error: --scenes <PATH> is required (or pass --self-test)", file=sys.stderr)
        return 2

    repo_root = Path(__file__).resolve().parent.parent
    app_bin = (args.bin or default_app_binary(repo_root)).resolve()
    if not app_bin.is_file():
        print(f"error: app binary not found at {app_bin} (build with `cargo build --release -p fn64-shell`)", file=sys.stderr)
        return 2

    scenes = load_scenes(args.scenes, rom_dir=args.rom_dir, script_dir=args.script_dir)
    baseline_data = load_baseline(args.baseline) if args.baseline is not None else None
    thresholds = Thresholds(
        max_emulation_slowdown_pct=args.max_slowdown_pct,
        max_hd_share_drop=args.max_hd_drop,
        max_ws_share_drop=args.max_ws_drop,
        max_native_share_drop=args.max_native_drop,
        max_non_idle_native_share_drop=args.max_native_drop,
        max_load_ratio=args.max_load_ratio,
    )

    ok, summary = run_suite(
        [str(app_bin)],
        scenes,
        thresholds,
        baseline_data=baseline_data,
        reports_dir=args.reports_dir,
        profile_dir=args.profile_dir,
        require_clean=args.require_clean,
        allow_busy_host=args.allow_busy_host,
        allow_no_audio=args.allow_no_audio,
        timeout_secs=args.timeout_secs,
    )

    raw_reports = summary.pop("_raw_reports", {})
    if args.summary_out is not None:
        args.summary_out.parent.mkdir(parents=True, exist_ok=True)
        args.summary_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    for entry in summary["scenes"]:
        rep = entry.get("report")
        if rep:
            emu = rep["emulation_ms"]
            wall = rep["wall_ms"]
            print(
                f"[check-app-play] {entry['id']}: {entry['status'].upper()} "
                f"mode={rep['engine_mode']} backend={rep['gpu_backend']} "
                f"scale={rep['scale']}x ws={rep['widescreen']} "
                f"emu_p50={emu['p50']:.3f}ms emu_p95={emu['p95']:.3f}ms "
                f"worst_fps={wall['worst_second_fps']:.2f} "
                f"native={rep['play_native_share']:.3f}/{rep['non_idle_native_share']:.3f} "
                f"hd={rep['hd_fields']}/{rep['fields_run']} sw={rep['hd_sd_switches']} "
                f"ws_f={rep['ws_fields']} "
                f"audio_active_underruns={rep['audio_active_underrun_slots']} "
                f"idle_silence={rep['audio_idle_silence_ms']:.1f}ms "
                f"visible={rep['window_visible_all_seconds']}"
            )
        else:
            print(f"[check-app-play] {entry['id']}: {entry['status'].upper()}")
        for err in entry.get("failures", []):
            print(f"  FAIL: {err}", file=sys.stderr)

    if ok and args.write_baseline is not None:
        write_baseline_file(args.write_baseline, raw_reports)
        print(f"[check-app-play] wrote baseline to {args.write_baseline}")

    if not ok:
        if not summary["scenes"]:
            for err in summary["failures"]:
                print(f"FAIL: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
