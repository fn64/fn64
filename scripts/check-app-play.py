#!/usr/bin/env python3
"""Cross-platform real-play scorecard runner for the release desktop app (fn64).

Runs a private scene list (`fn64.app-play-scenes.v1` or `fn64.flagship.v1`)
against the built release `fn64` / `fn64.exe` binary via `--play-script` /
`--play-report`, rejects disturbed hosts and occluded/minimized/unfocused
windows, binds reports to the exact engine revision + ROM + script digests, and
compares emulation wall time, emulation thread CPU time, active audio
underruns, HD/widescreen/native shares, and deterministic 1x + 4x pin hashes
against a baseline.

Usage:
  python3 scripts/check-app-play.py --self-test
  python3 scripts/check-app-play.py --scenes path/to/scenes.json --write-baseline base.json
  python3 scripts/check-app-play.py --scenes path/to/scenes.json --baseline base.json --require-clean
  python3 scripts/check-app-play.py --verify-receipt summary.json --scenes path/to/scenes.json --expected-engine-sha <SHA>
"""

from __future__ import annotations

import argparse
import contextlib
import ctypes
import dataclasses
import hashlib
import importlib.util
import io
import json
import math
import os
import platform
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence


def _load_app_play_metrics():
    path = Path(__file__).with_name("app_play_metrics.py")
    spec = importlib.util.spec_from_file_location("fn64_app_play_metrics", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {path}")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


APM = _load_app_play_metrics()

SCENES_SCHEMA_V1 = "fn64.app-play-scenes.v1"
FLAGSHIP_PANEL_SCHEMA_V1 = "fn64.flagship.v1"
BASELINE_SCHEMA_V1 = "fn64.app-play-baseline.v1"
REPORT_SCHEMA_V1 = "fn64.app-play-report.v1"
SUMMARY_SCHEMA_V1 = "fn64.app-play-check-summary.v1"
METRICS_SCHEMA_V1 = APM.METRICS_SCHEMA

SCALE_TO_FLAG = {
    1: "1x",
    2: "2x",
    4: "4x",
    8: "8x",
}

DEFAULT_ENGINE_MODE = APM.DEFAULT_ENGINE_MODE
VALID_ENGINE_MODES = APM.VALID_ENGINE_MODES
NATIVE_EXECUTION_LANES = APM.NATIVE_EXECUTION_LANES

SAFE_SCENE_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
HEX_RE = re.compile(r"^[0-9a-f]+$")

REQUIRED_REPORT_KEYS = (
    "schema",
    "outcome",
    "engine_sha",
    "dirty",
    "build_stamped",
    "platform",
    "arch",
    "gpu_backend",
    "active_renderer",
    "engine_mode",
    "execution_lane",
    "rom_sha256",
    "play_script_sha256",
    "input_provenance",
    "scale",
    "msaa",
    "widescreen",
    "texture_pack_active",
    "texture_pack_overrides",
    "target_fields",
    "play_start_field",
    "play_end_field",
    "fields_run",
    "unique_presents",
    "submitted_presents",
    "window_visible_all_seconds",
    "occluded_fields",
    "occlusion_transitions",
    "unfocused_fields",
    "focus_loss_transitions",
    "emulation_ms",
    "emulation_cpu_ms",
    "wall_ms",
    "canonical_instructions",
    "batched_idle_instructions",
    "native_instructions",
    "play_native_instructions",
    "play_non_idle_instructions",
    "dynamic_instructions",
    "idle_instructions",
    "non_idle_instructions",
    "play_native_share",
    "non_idle_native_share",
    "native_by_origin",
    "hd_fields",
    "hd_sd_switches",
    "ws_fields",
    "refusal_reasons",
    "audio_enabled",
    "audio_stream_hz",
    "audio_callbacks",
    "audio_underrun_slots",
    "audio_underrun_ms",
    "audio_idle_silence_ms",
    "audio_active_underrun_slots",
    "audio_idle_underrun_slots",
    "audio_contention_slots",
    "audio_dropped_slots",
    "audio_unobserved_underrun_slots",
    "audio_observation_drops",
    "pin_hashes",
    "hd_pin_hashes",
)


def _is_strict_int(value: Any) -> bool:
    return type(value) is int


def _is_nonneg_int(value: Any) -> bool:
    return type(value) is int and value >= 0


def _is_finite_number(value: Any) -> bool:
    if type(value) not in (int, float):
        return False
    try:
        return math.isfinite(float(value))
    except OverflowError:
        return False


def _is_nonneg_finite(value: Any) -> bool:
    return _is_finite_number(value) and float(value) >= 0.0


def _is_unit_share(value: Any) -> bool:
    return _is_finite_number(value) and 0.0 <= float(value) <= 1.0


def _is_hex(value: Any, length: int) -> bool:
    return isinstance(value, str) and len(value) == length and HEX_RE.match(value) is not None


def _is_optional_pin_hex(value: Any) -> bool:
    return value is None or _is_hex(value, 16)


def validate_scene_id(scene_id: Any, source: str = "scene") -> str:
    """Enforce a safe single filename component for report/profile paths."""
    if not isinstance(scene_id, str) or not scene_id:
        raise ValueError(f"{source}: scene id must be a non-empty string")
    if (
        "/" in scene_id
        or "\\" in scene_id
        or ".." in scene_id
        or scene_id in (".", "..")
        or Path(scene_id).name != scene_id
        or Path(scene_id).is_absolute()
        or not SAFE_SCENE_ID_RE.match(scene_id)
    ):
        raise ValueError(
            f"{source}: unsafe scene id {scene_id!r} "
            "(must be a safe single filename component matching [A-Za-z0-9][A-Za-z0-9._-]* without '..')"
        )
    return scene_id


def compute_normalized_rom_sha256(path: Path) -> str:
    """Compute SHA-256 of the big-endian (.z64) normalized N64 ROM image."""
    raw = path.read_bytes()
    if len(raw) >= 4:
        magic = raw[:4]
        if magic == b"\x37\x80\x40\x12":
            # Byte-swapped .v64 -> big-endian .z64
            buf = bytearray(raw)
            buf[0::2], buf[1::2] = raw[1::2], raw[0::2]
            raw = bytes(buf)
        elif magic == b"\x40\x12\x37\x80":
            # Word-swapped little-endian .n64 -> big-endian .z64
            buf = bytearray(raw)
            for off in range(0, len(buf) - (len(buf) % 4), 4):
                buf[off : off + 4] = raw[off : off + 4][::-1]
            raw = bytes(buf)
    return hashlib.sha256(raw).hexdigest()


def compute_file_sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def resolve_git_head(repo_root: Path) -> str | None:
    try:
        proc = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=str(repo_root),
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        if proc.returncode == 0:
            sha = proc.stdout.strip().lower()
            if _is_hex(sha, 40):
                return sha
    except Exception:
        pass
    return None


@dataclasses.dataclass(frozen=True)
class Thresholds:
    max_emulation_slowdown_pct: float = 5.0
    max_emulation_cpu_slowdown_pct: float = 5.0
    emulation_abs_floor_ms: float = 0.15
    max_emulation_p95_ms: float | None = None
    min_worst_second_fps: float | None = None
    max_worst_fps_drop: float = 2.0
    min_submission_coverage: float = 0.90
    max_submission_coverage_drop: float = 0.05
    max_audio_active_underrun_delta: int = 0
    max_audio_active_underrun_abs: int = 0
    max_hd_share_drop: float = 0.02
    max_hd_sd_switch_increase: int = 0
    max_ws_share_drop: float = 0.02
    max_native_share_drop: float = 0.01
    max_non_idle_native_share_drop: float = 0.01
    max_disturbed_wall_ms: float = 150.0
    max_load_ratio: float = 0.75

    def to_metric_thresholds(self) -> Any:
        return APM.MetricThresholds(
            max_emulation_slowdown_pct=self.max_emulation_slowdown_pct,
            max_emulation_cpu_slowdown_pct=self.max_emulation_cpu_slowdown_pct,
            emulation_abs_floor_ms=self.emulation_abs_floor_ms,
            max_emulation_p95_ms=self.max_emulation_p95_ms,
            min_worst_second_fps=self.min_worst_second_fps,
            max_worst_fps_drop=self.max_worst_fps_drop,
            min_submission_coverage=self.min_submission_coverage,
            max_submission_coverage_drop=self.max_submission_coverage_drop,
            max_hd_share_drop=self.max_hd_share_drop,
            max_ws_share_drop=self.max_ws_share_drop,
            max_hd_sd_switch_increase=self.max_hd_sd_switch_increase,
            max_native_share_drop=self.max_native_share_drop,
            max_non_idle_native_share_drop=self.max_non_idle_native_share_drop,
            max_audio_active_underrun_abs=self.max_audio_active_underrun_abs,
            max_audio_active_underrun_delta=self.max_audio_active_underrun_delta,
        )

    def with_overrides(self, overrides: Mapping[str, Any] | None) -> "Thresholds":
        if not overrides:
            return self
        valid = {f.name for f in dataclasses.fields(self)}
        unknown = sorted(set(overrides) - valid)
        if unknown:
            raise ValueError(f"unknown threshold keys: {', '.join(unknown)}")
        data = dataclasses.asdict(self)
        for key, value in overrides.items():
            if key in ("max_audio_active_underrun_abs", "max_audio_active_underrun_delta"):
                if not _is_nonneg_int(value):
                    raise ValueError(f"{key} must be a non-negative int, got {value!r}")
                # Scene overrides may tighten audio ceilings, never weaken them above caller limits.
                data[key] = min(int(data[key]), int(value))
            else:
                data[key] = value
        return Thresholds(**data)


@dataclasses.dataclass(frozen=True)
class SceneSpec:
    scene_id: str
    rom: Path
    play_script: Path
    fields: int | None = None
    play_window_start: int | None = None
    pin_fields: tuple[int, ...] = ()
    engine_mode: str = DEFAULT_ENGINE_MODE
    scale: int | None = None
    msaa: str | None = None
    widescreen: str | None = None
    expected_texture_pack_active: bool | None = None
    min_unique_presents: int = 1
    expected_gpu_backend: str | None = None
    expected_rom_sha256: str | None = None
    expected_script_sha256: str | None = None
    allow_audio_disabled: bool = False
    allow_missing_hd_pins: bool = False
    target_hz: int | None = None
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


def _unique_object_pairs(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON object key")
    return obj


def _load_flagship_panel(
    path: Path,
    raw: Mapping[str, Any],
    rom_dir: Path | None,
    script_dir: Path | None,
    *,
    expected_engine_mode: str | None = None,
) -> list[SceneSpec]:
    if expected_engine_mode is not None and expected_engine_mode not in VALID_ENGINE_MODES:
        raise ValueError(
            f"{path}: expected_engine_mode must be 'dynamic' or 'native', got {expected_engine_mode!r}"
        )
    entries = raw.get("scenes")
    if not isinstance(entries, dict) or not entries:
        raise ValueError(f"{path}: `scenes` must be a non-empty object for {FLAGSHIP_PANEL_SCHEMA_V1}")

    base_dir = path.parent.resolve()
    scenes: list[SceneSpec] = []
    for rom_sha, item in entries.items():
        if not _is_hex(rom_sha, 64) or not isinstance(item, dict):
            raise ValueError(
                f"{path}: flagship panel keys must be 64-char lowercase hex ROM SHA-256 digests"
            )
        validate_scene_id(rom_sha, str(path))
        rom_raw = item.get("rom")
        script_raw = item.get("script")
        pins_raw = item.get("pins")
        if not isinstance(rom_raw, str) or not rom_raw:
            raise ValueError(f"{path}: flagship scene {rom_sha!r} missing string `rom`")
        if not isinstance(script_raw, str) or not script_raw:
            raise ValueError(f"{path}: flagship scene {rom_sha!r} missing string `script`")
        if (
            not isinstance(pins_raw, list)
            or not pins_raw
            or any(not _is_strict_int(p) or p < 1 for p in pins_raw)
            or pins_raw != sorted(set(pins_raw))
        ):
            raise ValueError(
                f"{path}: flagship scene {rom_sha!r} `pins` must be strictly increasing positive integers"
            )
        if "engine_mode" in item:
            raw_engine_mode = item["engine_mode"]
            if raw_engine_mode not in VALID_ENGINE_MODES:
                raise ValueError(
                    f"{path}: flagship scene {rom_sha!r} `engine_mode` must be 'dynamic' or 'native'"
                )
        else:
            raw_engine_mode = None
        scene_engine_mode = (
            expected_engine_mode
            if expected_engine_mode is not None
            else (raw_engine_mode if raw_engine_mode is not None else DEFAULT_ENGINE_MODE)
        )
        rom_path = _resolve_scene_path(rom_raw, base_dir, rom_dir)
        script_path = _resolve_scene_path(script_raw, base_dir, script_dir)
        if rom_path.is_file():
            actual_rom_sha = compute_normalized_rom_sha256(rom_path)
            if actual_rom_sha != rom_sha:
                raise ValueError(
                    f"{path}: flagship scene ROM {rom_path} normalized SHA-256 "
                    f"{actual_rom_sha} != panel key {rom_sha}"
                )
        script_sha = compute_file_sha256(script_path) if script_path.is_file() else None
        target_hz_raw = item.get("target_hz")
        if target_hz_raw is not None:
            target_hz: int | None = APM.resolve_target_hz({"target_hz": target_hz_raw})
        elif "tv_standard" in item and item["tv_standard"] is not None:
            target_hz = APM.resolve_target_hz({"tv_standard": item["tv_standard"]})
        else:
            target_hz = None

        base_scene = SceneSpec(
            scene_id=rom_sha,
            rom=rom_path,
            play_script=script_path,
            fields=pins_raw[-1],
            play_window_start=pins_raw[0],
            pin_fields=tuple(pins_raw),
            engine_mode=scene_engine_mode,
            scale=4,
            msaa="4x",
            widescreen="16:9",
            expected_texture_pack_active=False,
            min_unique_presents=1,
            expected_rom_sha256=rom_sha,
            expected_script_sha256=script_sha,
            target_hz=target_hz,
            extra_args=("--hd-textures", "false"),
        )
        scenes.append(base_scene)

        pack_raw = item.get("pack")
        if pack_raw is not None:
            if not isinstance(pack_raw, str) or not pack_raw:
                raise ValueError(f"{path}: flagship scene {rom_sha!r} invalid `pack`")
            pack_path = _resolve_scene_path(pack_raw, base_dir, rom_dir)
            pack_scene_id = validate_scene_id(f"{rom_sha}_pack", str(path))
            scenes.append(
                SceneSpec(
                    scene_id=pack_scene_id,
                    rom=rom_path,
                    play_script=script_path,
                    fields=pins_raw[-1],
                    play_window_start=pins_raw[0],
                    pin_fields=tuple(pins_raw),
                    engine_mode=scene_engine_mode,
                    scale=4,
                    msaa="4x",
                    widescreen="16:9",
                    expected_texture_pack_active=True,
                    min_unique_presents=1,
                    expected_rom_sha256=rom_sha,
                    expected_script_sha256=script_sha,
                    target_hz=target_hz,
                    extra_args=("--hd-texture-pack", str(pack_path)),
                )
            )
    return scenes


def load_scenes(
    path: Path,
    rom_dir: Path | None = None,
    script_dir: Path | None = None,
    *,
    expected_engine_mode: str | None = None,
) -> list[SceneSpec]:
    if expected_engine_mode is not None and expected_engine_mode not in VALID_ENGINE_MODES:
        raise ValueError(
            f"{path}: expected_engine_mode must be 'dynamic' or 'native', got {expected_engine_mode!r}"
        )
    raw = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_object_pairs)
    if not isinstance(raw, dict):
        raise ValueError(f"{path}: expected top-level JSON object")
    schema = raw.get("schema")
    if schema == FLAGSHIP_PANEL_SCHEMA_V1:
        return _load_flagship_panel(
            path, raw, rom_dir, script_dir, expected_engine_mode=expected_engine_mode
        )
    if schema != SCENES_SCHEMA_V1:
        raise ValueError(
            f"{path}: expected schema {SCENES_SCHEMA_V1!r} or {FLAGSHIP_PANEL_SCHEMA_V1!r}, "
            f"got {schema!r}"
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
        scene_id = validate_scene_id(item.get("id"), f"{path}: scene[{idx}]")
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
        if fields is not None and (not _is_strict_int(fields) or fields < 1):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `fields`: {fields!r}")

        play_window_start = item.get("play_window_start")
        if play_window_start is not None and (
            not _is_strict_int(play_window_start) or play_window_start < 1
        ):
            raise ValueError(
                f"{path}: scene {scene_id!r} invalid `play_window_start`: {play_window_start!r}"
            )
        if fields is not None and play_window_start is not None and play_window_start > fields:
            raise ValueError(
                f"{path}: scene {scene_id!r} `play_window_start` ({play_window_start}) > `fields` ({fields})"
            )

        pin_raw = item.get("pin_fields", [])
        if not isinstance(pin_raw, list) or any(not _is_strict_int(f) or f < 1 for f in pin_raw):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `pin_fields`: {pin_raw!r}")

        if "engine_mode" in item:
            raw_engine_mode = item["engine_mode"]
            if raw_engine_mode not in VALID_ENGINE_MODES:
                raise ValueError(
                    f"{path}: scene {scene_id!r} `engine_mode` must be 'dynamic' or 'native'"
                )
        else:
            raw_engine_mode = None
        engine_mode = (
            expected_engine_mode
            if expected_engine_mode is not None
            else (raw_engine_mode if raw_engine_mode is not None else DEFAULT_ENGINE_MODE)
        )

        scale = item.get("scale")
        if scale is not None and (not _is_strict_int(scale) or scale not in SCALE_TO_FLAG):
            raise ValueError(
                f"{path}: scene {scene_id!r} `scale` must be one of {sorted(SCALE_TO_FLAG)}"
            )

        widescreen = item.get("widescreen")
        if widescreen is not None and widescreen not in ("classic", "16:9", "21:9"):
            raise ValueError(
                f"{path}: scene {scene_id!r} `widescreen` must be 'classic', '16:9', or '21:9'"
            )

        msaa = item.get("msaa")
        if msaa is not None and msaa not in ("off", "4x"):
            raise ValueError(f"{path}: scene {scene_id!r} `msaa` must be 'off' or '4x'")

        expected_pack = item.get("expected_texture_pack_active")
        if expected_pack is not None and not isinstance(expected_pack, bool):
            raise ValueError(
                f"{path}: scene {scene_id!r} `expected_texture_pack_active` must be boolean"
            )

        min_unique = item.get("min_unique_presents", 1)
        if not _is_nonneg_int(min_unique):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `min_unique_presents`")

        expected_backend = item.get("expected_gpu_backend")
        if expected_backend is not None and not isinstance(expected_backend, str):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `expected_gpu_backend`")

        expected_rom_sha = item.get("expected_rom_sha256")
        if expected_rom_sha is not None and not _is_hex(expected_rom_sha, 64):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `expected_rom_sha256`")

        expected_script_sha = item.get("expected_script_sha256")
        if expected_script_sha is not None and not _is_hex(expected_script_sha, 64):
            raise ValueError(f"{path}: scene {scene_id!r} invalid `expected_script_sha256`")

        target_hz_raw = item.get("target_hz")
        if target_hz_raw is not None:
            target_hz: int | None = APM.resolve_target_hz({"target_hz": target_hz_raw})
        elif "tv_standard" in item and item["tv_standard"] is not None:
            target_hz = APM.resolve_target_hz({"tv_standard": item["tv_standard"]})
        else:
            target_hz = None

        extra_args_raw = item.get("extra_args", [])
        if not isinstance(extra_args_raw, list) or any(not isinstance(a, str) for a in extra_args_raw):
            raise ValueError(f"{path}: scene {scene_id!r} `extra_args` must be a list of strings")
        if engine_mode == "native" and "--no-native" in extra_args_raw:
            raise ValueError(
                f"{path}: scene {scene_id!r} conflicts: engine_mode='native' cannot include '--no-native' in extra_args"
            )

        thresholds_raw = item.get("thresholds", {})
        if not isinstance(thresholds_raw, dict):
            raise ValueError(f"{path}: scene {scene_id!r} `thresholds` must be an object")

        rom_path = _resolve_scene_path(rom_raw, base_dir, rom_dir)
        script_path = _resolve_scene_path(script_raw, base_dir, script_dir)
        if expected_rom_sha is None and rom_path.is_file():
            expected_rom_sha = compute_normalized_rom_sha256(rom_path)
        if expected_script_sha is None and script_path.is_file():
            expected_script_sha = compute_file_sha256(script_path)

        scenes.append(
            SceneSpec(
                scene_id=scene_id,
                rom=rom_path,
                play_script=script_path,
                fields=fields,
                play_window_start=play_window_start,
                pin_fields=tuple(pin_raw),
                engine_mode=engine_mode,
                scale=scale,
                msaa=msaa,
                widescreen=widescreen,
                expected_texture_pack_active=expected_pack,
                min_unique_presents=min_unique,
                expected_gpu_backend=expected_backend,
                expected_rom_sha256=expected_rom_sha,
                expected_script_sha256=expected_script_sha,
                allow_audio_disabled=bool(item.get("allow_audio_disabled", False)),
                allow_missing_hd_pins=bool(item.get("allow_missing_hd_pins", False)),
                target_hz=target_hz,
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
    if scene.play_window_start is not None:
        cmd.extend(["--play-window-start", str(scene.play_window_start)])
    if scene.pin_fields:
        cmd.extend(["--play-pin-fields", ",".join(str(f) for f in scene.pin_fields)])
    if scene.scale is not None:
        cmd.extend(["--render-scale", SCALE_TO_FLAG[scene.scale]])
    if scene.msaa is not None:
        cmd.extend(["--msaa", scene.msaa])
    if scene.widescreen is not None:
        cmd.extend(["--widescreen-mode", scene.widescreen])
    if scene.engine_mode == "native" and "--no-native" in scene.extra_args:
        raise ValueError(
            f"scene {scene.scene_id!r} conflicts: engine_mode='native' cannot include '--no-native' in extra_args"
        )
    if scene.engine_mode == "dynamic" and "--no-native" not in scene.extra_args:
        cmd.append("--no-native")
    if profile_dir is not None:
        cmd.extend(["--profile-dir", str(profile_dir)])
    cmd.extend(scene.extra_args)
    return cmd


def _validate_timing_block(
    block: Any,
    name: str,
    required_keys: tuple[str, ...],
    failures: list[str],
) -> Mapping[str, float] | None:
    if not isinstance(block, Mapping):
        failures.append(f"malformed {name} object (expected JSON object, got {type(block).__name__})")
        return None
    parsed: dict[str, float] = {}
    for key in required_keys:
        if key not in block:
            failures.append(f"{name} missing required key {key!r}")
            return None
        val = block[key]
        if not _is_nonneg_finite(val):
            failures.append(f"{name}.{key} must be a finite non-negative number (got {val!r})")
            return None
        parsed[key] = float(val)
    if parsed["p50"] > parsed["p95"] + 1e-6 or parsed["p95"] > parsed["max"] + 1e-6:
        failures.append(
            f"{name} quantiles out of order: p50={parsed['p50']}, p95={parsed['p95']}, max={parsed['max']}"
        )
    return parsed


def validate_report(
    report: Any,
    scene: SceneSpec,
    thresholds: Thresholds,
    require_clean: bool = False,
    allow_no_audio: bool = False,
    expected_engine_sha: str | None = None,
) -> list[str]:
    """Strictly validate structural integrity, identity binding, visibility/focus,
    numeric finiteness/ranges, audio accounting, and counter consistency."""
    if not isinstance(report, Mapping):
        return [f"malformed play report: expected JSON object, got {type(report).__name__}"]

    missing = [key for key in REQUIRED_REPORT_KEYS if key not in report]
    if missing:
        return [f"report missing required keys: {', '.join(missing)}"]

    failures: list[str] = []

    if report["schema"] != REPORT_SCHEMA_V1:
        failures.append(
            f"unexpected report schema {report['schema']!r} (expected {REPORT_SCHEMA_V1!r})"
        )
    if "metrics_schema" in report and report["metrics_schema"] != APM.METRICS_SCHEMA:
        failures.append(
            f"incompatible metrics_schema {report['metrics_schema']!r} (expected {APM.METRICS_SCHEMA!r})"
        )
    if "metrics_version" in report and (
        type(report["metrics_version"]) is not int or report["metrics_version"] != APM.METRICS_VERSION
    ):
        failures.append(
            f"incompatible metrics_version {report['metrics_version']!r} (expected {APM.METRICS_VERSION})"
        )
    if report["outcome"] != "completed":
        failures.append(f"run did not complete cleanly: outcome={report['outcome']!r}")

    # Revision, ROM, and play-script identity binding (B7).
    engine_sha = report["engine_sha"]
    if not isinstance(engine_sha, str) or not engine_sha:
        failures.append("engine_sha must be a non-empty string")
    if require_clean:
        if report["dirty"] is not False or report["build_stamped"] is not True:
            failures.append(
                f"build is dirty or unstamped (engine_sha={engine_sha!r}, "
                f"dirty={report['dirty']!r}, build_stamped={report['build_stamped']!r})"
            )
        elif not _is_hex(engine_sha, 40):
            failures.append(
                f"clean build requires 40-char lowercase hex engine_sha (got {engine_sha!r})"
            )
    if expected_engine_sha is not None:
        if not _is_hex(expected_engine_sha, 40):
            failures.append(f"invalid expected_engine_sha {expected_engine_sha!r}")
        elif engine_sha != expected_engine_sha:
            failures.append(
                f"engine_sha mismatch: report has {engine_sha!r}, expected {expected_engine_sha!r}"
            )

    rom_sha = report["rom_sha256"]
    if not _is_hex(rom_sha, 64):
        failures.append(f"rom_sha256 must be 64 lowercase hex chars (got {rom_sha!r})")
    elif scene.expected_rom_sha256 is None:
        failures.append(
            f"cannot verify rom_sha256 binding: ROM {scene.rom} unavailable and expected_rom_sha256 unset"
        )
    elif rom_sha != scene.expected_rom_sha256:
        failures.append(
            f"rom_sha256 mismatch: report has {rom_sha!r}, expected {scene.expected_rom_sha256!r}"
        )

    script_sha = report["play_script_sha256"]
    if not _is_hex(script_sha, 64):
        failures.append(
            f"play_script_sha256 must be 64 lowercase hex chars (got {script_sha!r})"
        )
    elif scene.expected_script_sha256 is None:
        failures.append(
            f"cannot verify play_script_sha256 binding: script {scene.play_script} unavailable and expected_script_sha256 unset"
        )
    elif script_sha != scene.expected_script_sha256:
        failures.append(
            f"play_script_sha256 mismatch: report has {script_sha!r}, expected {scene.expected_script_sha256!r}"
        )

    for str_key in (
        "platform",
        "arch",
        "gpu_backend",
        "active_renderer",
        "widescreen",
        "input_provenance",
    ):
        if not isinstance(report[str_key], str) or not report[str_key].strip():
            failures.append(f"{str_key} must be a non-empty string (got {report[str_key]!r})")

    # Strict non-negative integer field checks (reject bools, floats, negatives).
    int_keys = (
        "scale",
        "texture_pack_overrides",
        "target_fields",
        "play_start_field",
        "play_end_field",
        "fields_run",
        "unique_presents",
        "submitted_presents",
        "occluded_fields",
        "occlusion_transitions",
        "unfocused_fields",
        "focus_loss_transitions",
        "canonical_instructions",
        "batched_idle_instructions",
        "native_instructions",
        "play_native_instructions",
        "play_non_idle_instructions",
        "dynamic_instructions",
        "idle_instructions",
        "non_idle_instructions",
        "hd_fields",
        "hd_sd_switches",
        "ws_fields",
        "audio_callbacks",
        "audio_underrun_slots",
        "audio_active_underrun_slots",
        "audio_idle_underrun_slots",
        "audio_contention_slots",
        "audio_dropped_slots",
        "audio_unobserved_underrun_slots",
        "audio_observation_drops",
    )
    bad_ints = [k for k in int_keys if not _is_nonneg_int(report[k])]
    if bad_ints:
        failures.append(f"non-integer or negative counter(s): {', '.join(bad_ints)}")
        return failures

    target_fields = report["target_fields"]
    play_start_field = report["play_start_field"]
    play_end_field = report["play_end_field"]
    fields_run = report["fields_run"]
    if target_fields < 1 or fields_run < target_fields:
        failures.append(
            f"incomplete field count: fields_run={fields_run} < target_fields={target_fields}"
        )
    if scene.fields is not None and fields_run != scene.fields:
        failures.append(f"fields_run={fields_run} != requested scene fields={scene.fields}")
    if not (1 <= play_start_field <= play_end_field <= fields_run):
        failures.append(
            f"invalid play window bounds: play_start_field={play_start_field}, "
            f"play_end_field={play_end_field}, fields_run={fields_run}"
        )
    if play_end_field != fields_run:
        failures.append(
            f"truncated play window: play_end_field={play_end_field} != fields_run={fields_run}"
        )
    if scene.play_window_start is not None and play_start_field != scene.play_window_start:
        failures.append(
            f"play_start_field={play_start_field} != requested {scene.play_window_start}"
        )
    elif scene.play_window_start is None and scene.pin_fields and play_start_field > min(scene.pin_fields):
        failures.append(
            f"play_start_field={play_start_field} exceeds earliest pin field {min(scene.pin_fields)}"
        )

    # Visibility AND foreground focus enforcement (B4).
    if report["window_visible_all_seconds"] is not True:
        failures.append(
            "run discarded: window_visible_all_seconds is false "
            f"(occluded_fields={report['occluded_fields']}, "
            f"occlusion_transitions={report['occlusion_transitions']}, "
            f"unfocused_fields={report['unfocused_fields']}, "
            f"focus_loss_transitions={report['focus_loss_transitions']}, "
            f"submitted_presents={report['submitted_presents']})"
        )
    if report["occluded_fields"] > 0 or report["occlusion_transitions"] > 0:
        failures.append(
            "run discarded: non-zero occlusion counters "
            f"(occluded_fields={report['occluded_fields']}, "
            f"occlusion_transitions={report['occlusion_transitions']})"
        )
    if report["unfocused_fields"] > 0 or report["focus_loss_transitions"] > 0:
        failures.append(
            "run discarded: window lost foreground focus during run "
            f"(unfocused_fields={report['unfocused_fields']}, "
            f"focus_loss_transitions={report['focus_loss_transitions']})"
        )

    # Post-present picture accounting invariants (B6).
    submitted = report["submitted_presents"]
    unique_presents = report["unique_presents"]
    hd_fields = report["hd_fields"]
    ws_fields = report["ws_fields"]
    if submitted < 1:
        failures.append("run discarded: submitted_presents=0 (window never presented)")
    if submitted > fields_run:
        failures.append(
            f"impossible present count: submitted_presents={submitted} > fields_run={fields_run}"
        )
    if unique_presents > submitted:
        failures.append(
            f"impossible picture count: unique_presents={unique_presents} > submitted_presents={submitted}"
        )
    if unique_presents < scene.min_unique_presents:
        failures.append(
            f"unique_presents={unique_presents} < min_unique_presents={scene.min_unique_presents}"
        )
    if hd_fields > submitted:
        failures.append(
            f"impossible geometry count: hd_fields={hd_fields} > submitted_presents={submitted}"
        )
    if ws_fields > submitted:
        failures.append(
            f"impossible geometry count: ws_fields={ws_fields} > submitted_presents={submitted}"
        )

    # Mode, lane, scale, widescreen, backend checks (B7).
    engine_mode = report["engine_mode"]
    execution_lane = report["execution_lane"]
    if engine_mode != scene.engine_mode:
        failures.append(
            f"engine_mode mismatch: got {engine_mode!r}, expected {scene.engine_mode!r}"
        )
    if engine_mode == "native":
        if execution_lane not in NATIVE_EXECUTION_LANES:
            failures.append(
                f"inconsistent execution_lane {execution_lane!r} for engine_mode='native'"
            )
    elif engine_mode == "dynamic":
        if execution_lane != "dynamic":
            failures.append(
                f"inconsistent execution_lane {execution_lane!r} for engine_mode='dynamic'"
            )
    else:
        failures.append(f"invalid engine_mode {engine_mode!r}")

    if report["scale"] not in SCALE_TO_FLAG:
        failures.append(f"invalid scale {report['scale']!r}")
    elif scene.scale is not None and report["scale"] != scene.scale:
        failures.append(f"scale mismatch: got {report['scale']}x, expected {scene.scale}x")
    if report["msaa"] not in ("off", "4x"):
        failures.append(f"invalid msaa {report['msaa']!r}")
    elif scene.msaa is not None and report["msaa"] != scene.msaa:
        failures.append(f"msaa mismatch: got {report['msaa']!r}, expected {scene.msaa!r}")
    if scene.widescreen is not None and report["widescreen"] != scene.widescreen:
        failures.append(
            f"widescreen mismatch: got {report['widescreen']!r}, expected {scene.widescreen!r}"
        )
    texture_pack_active = report["texture_pack_active"]
    if not isinstance(texture_pack_active, bool):
        failures.append(
            f"texture_pack_active must be boolean (got {texture_pack_active!r})"
        )
    else:
        if texture_pack_active and report["texture_pack_overrides"] < 1:
            failures.append(
                "texture_pack_active is true but texture_pack_overrides=0"
            )
        if (
            scene.expected_texture_pack_active is not None
            and texture_pack_active is not scene.expected_texture_pack_active
        ):
            failures.append(
                f"texture_pack_active mismatch: got {texture_pack_active!r}, "
                f"expected {scene.expected_texture_pack_active!r}"
            )
    if (
        scene.expected_gpu_backend is not None
        and str(report["gpu_backend"]).lower() != scene.expected_gpu_backend.lower()
    ):
        failures.append(
            f"gpu_backend mismatch: got {report['gpu_backend']!r}, expected {scene.expected_gpu_backend!r}"
        )

    # Instruction counters & native share consistency (B1, B2, B7).
    canonical = report["canonical_instructions"]
    batched_idle = report["batched_idle_instructions"]
    idle = report["idle_instructions"]
    non_idle = report["non_idle_instructions"]
    native_ins = report["native_instructions"]
    play_native = report["play_native_instructions"]
    play_non_idle = report["play_non_idle_instructions"]
    dynamic_ins = report["dynamic_instructions"]

    if canonical == 0 or non_idle == 0 or play_non_idle == 0:
        failures.append(
            f"zero instruction counters: canonical={canonical}, non_idle={non_idle}, "
            f"play_non_idle={play_non_idle}"
        )
    if batched_idle != idle or batched_idle > canonical:
        failures.append(
            f"inconsistent idle instruction counters: batched_idle={batched_idle}, "
            f"idle={idle}, canonical={canonical}"
        )
    if non_idle + idle != canonical:
        failures.append(
            f"instruction conservation mismatch: non_idle({non_idle}) + idle({idle}) != canonical({canonical})"
        )
    if native_ins + dynamic_ins != non_idle:
        failures.append(
            f"instruction conservation mismatch: native({native_ins}) + dynamic({dynamic_ins}) != non_idle({non_idle})"
        )
    if play_native > native_ins or play_native > play_non_idle or play_non_idle > non_idle:
        failures.append(
            f"inconsistent play-window instruction counters: play_native={play_native}, "
            f"play_non_idle={play_non_idle}, native={native_ins}, non_idle={non_idle}"
        )
    play_dynamic = play_non_idle - play_native
    if play_dynamic > dynamic_ins:
        failures.append(
            f"play-window dynamic conservation mismatch: play_dynamic({play_dynamic}) > "
            f"dynamic_instructions({dynamic_ins})"
        )
    if play_start_field == 1 and (play_native != native_ins or play_non_idle != non_idle):
        failures.append(
            f"full-run play window (play_start_field=1) must match full instruction totals: "
            f"play=({play_native}/{play_non_idle}) != full=({native_ins}/{non_idle})"
        )
    if engine_mode == "native" and (native_ins == 0 or play_native == 0):
        failures.append(
            f"native mode reported zero native instructions "
            f"(native_instructions={native_ins}, play_native_instructions={play_native})"
        )
    if engine_mode == "dynamic" and (native_ins != 0 or play_native != 0):
        failures.append(
            f"dynamic mode reported non-zero native instructions "
            f"(native_instructions={native_ins}, play_native_instructions={play_native})"
        )

    play_share = report["play_native_share"]
    non_idle_share = report["non_idle_native_share"]
    if not _is_unit_share(play_share):
        failures.append(f"play_native_share out of range [0, 1]: {play_share!r}")
    elif play_non_idle > 0 and abs(float(play_share) - (play_native / play_non_idle)) > 1e-4:
        failures.append(
            f"play_native_share={play_share} disagrees with play_native/play_non_idle="
            f"{play_native / play_non_idle:.6f}"
        )
    if not _is_unit_share(non_idle_share):
        failures.append(f"non_idle_native_share out of range [0, 1]: {non_idle_share!r}")
    elif non_idle > 0 and abs(float(non_idle_share) - (native_ins / non_idle)) > 1e-4:
        failures.append(
            f"non_idle_native_share={non_idle_share} disagrees with native/non_idle="
            f"{native_ins / non_idle:.6f}"
        )

    # Audio accounting & live-callback verification (B1, B5).
    audio_enabled = report["audio_enabled"]
    if not isinstance(audio_enabled, bool):
        failures.append(f"audio_enabled must be boolean (got {audio_enabled!r})")
    if not _is_nonneg_finite(report["audio_underrun_ms"]):
        failures.append(f"invalid audio_underrun_ms: {report['audio_underrun_ms']!r}")
    if not _is_nonneg_finite(report["audio_idle_silence_ms"]):
        failures.append(f"invalid audio_idle_silence_ms: {report['audio_idle_silence_ms']!r}")

    total_slots = report["audio_underrun_slots"]
    active_slots = report["audio_active_underrun_slots"]
    idle_slots = report["audio_idle_underrun_slots"]
    contention_slots = report["audio_contention_slots"]
    unobserved_slots = report["audio_unobserved_underrun_slots"]
    obs_drops = report["audio_observation_drops"]
    if active_slots + idle_slots != total_slots:
        failures.append(
            f"audio slot conservation mismatch: active({active_slots}) + idle({idle_slots}) != total({total_slots})"
        )
    if active_slots < contention_slots:
        failures.append(
            f"audio contention conservation mismatch: active({active_slots}) < contention({contention_slots})"
        )
    if obs_drops > 0:
        failures.append(
            f"audio observation loss detected: audio_observation_drops={obs_drops}"
        )
    if unobserved_slots > 0:
        failures.append(
            f"unobserved audio underrun slots detected: audio_unobserved_underrun_slots={unobserved_slots}"
        )

    if audio_enabled is True:
        if report["audio_callbacks"] < 1:
            failures.append(
                "audio_callbacks is 0 (live audio stream never serviced a callback)"
            )
        stream_hz = report["audio_stream_hz"]
        if not _is_strict_int(stream_hz) or stream_hz <= 0:
            failures.append(f"invalid audio_stream_hz for live audio: {stream_hz!r}")
    elif not allow_no_audio and not scene.allow_audio_disabled:
        failures.append(
            "audio_enabled is false (real-play scorecard requires live audio unless allowed)"
        )

    # Validate timing dicts (emulation_ms, emulation_cpu_ms, wall_ms) (B1, B3).
    emu = _validate_timing_block(
        report["emulation_ms"], "emulation_ms", ("p50", "p95", "max", "mean"), failures
    )
    _validate_timing_block(
        report["emulation_cpu_ms"],
        "emulation_cpu_ms",
        ("p50", "p95", "max", "mean"),
        failures,
    )
    wall = _validate_timing_block(
        report["wall_ms"], "wall_ms", ("p50", "p95", "max", "worst_second_fps"), failures
    )
    if emu is not None and wall is not None:
        if wall["max"] > thresholds.max_disturbed_wall_ms and emu["max"] < wall["max"] * 0.5:
            failures.append(
                f"disturbed run detected: wall_ms.max={wall['max']:.2f}ms exceeded "
                f"{thresholds.max_disturbed_wall_ms:.1f}ms while emulation_ms.max={emu['max']:.2f}ms"
            )

    # Validate 1x native and 4x/HD pin hashes (B6).
    pins = report["pin_hashes"]
    hd_pins = report["hd_pin_hashes"]
    if not isinstance(pins, Mapping):
        failures.append("malformed pin_hashes map")
    else:
        for k, v in pins.items():
            if not isinstance(k, str) or not _is_optional_pin_hex(v):
                failures.append(f"malformed pin_hashes[{k!r}]={v!r}")
        for pin in scene.pin_fields:
            key = str(pin)
            if not _is_hex(pins.get(key), 16):
                failures.append(f"missing deterministic 1x pin hash for field {key}")

    if not isinstance(hd_pins, Mapping):
        failures.append("malformed hd_pin_hashes map")
    else:
        for k, v in hd_pins.items():
            if not isinstance(k, str) or not _is_optional_pin_hex(v):
                failures.append(f"malformed hd_pin_hashes[{k!r}]={v!r}")
        if report["scale"] > 1 and hd_fields > 0 and scene.pin_fields and not scene.allow_missing_hd_pins:
            present_hd_pins = [str(pin) for pin in scene.pin_fields if _is_hex(hd_pins.get(str(pin)), 16)]
            if not present_hd_pins:
                failures.append(
                    "missing enhanced 4x/HD pin hashes despite scale>1 and hd_fields>0"
                )
            elif hd_fields == submitted:
                for pin in scene.pin_fields:
                    key = str(pin)
                    if not _is_hex(hd_pins.get(key), 16):
                        failures.append(f"missing enhanced HD pin hash for field {key}")

    if not isinstance(report["refusal_reasons"], Mapping):
        failures.append("malformed refusal_reasons map")
    else:
        for k, v in report["refusal_reasons"].items():
            if not isinstance(k, str) or not _is_nonneg_int(v):
                failures.append(f"malformed refusal_reasons[{k!r}]={v!r}")
    if not isinstance(report["native_by_origin"], Mapping):
        failures.append("malformed native_by_origin map")
    else:
        origin_ok = True
        origin_total = 0
        for k, v in report["native_by_origin"].items():
            if not isinstance(k, str) or not _is_nonneg_int(v):
                failures.append(f"malformed native_by_origin[{k!r}]={v!r}")
                origin_ok = False
            else:
                origin_total += v
        if origin_ok and origin_total != native_ins:
            failures.append(
                f"native_by_origin conservation mismatch: sum(native_by_origin)={origin_total} "
                f"!= native_instructions={native_ins}"
            )

    return failures


def compare_against_baseline(
    actual: Mapping[str, Any],
    baseline: Mapping[str, Any] | None,
    thresholds: Thresholds,
    *,
    target_hz: int | None = None,
) -> list[str]:
    """Compare one valid play report against absolute product gates and optional baseline."""
    failures: list[str] = []
    metric_thresholds = thresholds.to_metric_thresholds()
    try:
        actual_metrics = APM.compute_metrics(actual, target_hz=target_hz, thresholds=metric_thresholds)
    except (ValueError, KeyError, TypeError) as exc:
        return [f"invalid report metrics: {exc}"]

    abs_findings = APM.evaluate_absolute_gates(actual_metrics, metric_thresholds)
    if baseline is None:
        for finding in abs_findings:
            if finding.kind == "active_audio_underrun":
                failures.append(
                    f"{finding.message} "
                    f"(audio_underrun_slots={actual['audio_underrun_slots']}, "
                    f"audio_idle_silence_ms={actual['audio_idle_silence_ms']})"
                )
            else:
                failures.append(finding.message)
        return failures

    # 0. Strict baseline identity, play-window, and measurement-configuration binding (R2-1, R2-3).
    if not _is_hex(baseline.get("rom_sha256"), 64):
        failures.append("baseline missing valid rom_sha256 (regenerate baseline)")
    elif actual["rom_sha256"] != baseline["rom_sha256"]:
        failures.append(
            f"baseline rom_sha256 mismatch: report has {actual['rom_sha256']!r}, "
            f"baseline has {baseline['rom_sha256']!r}"
        )

    if not _is_hex(baseline.get("play_script_sha256"), 64):
        failures.append("baseline missing valid play_script_sha256 (regenerate baseline)")
    elif actual["play_script_sha256"] != baseline["play_script_sha256"]:
        failures.append(
            f"baseline play_script_sha256 mismatch: report has {actual['play_script_sha256']!r}, "
            f"baseline has {baseline['play_script_sha256']!r}"
        )

    for window_key in ("play_start_field", "play_end_field", "fields_run"):
        b_win = baseline.get(window_key)
        if not _is_strict_int(b_win) or b_win < 1:
            failures.append(f"baseline missing valid {window_key} (regenerate baseline)")
        elif actual[window_key] != b_win:
            failures.append(
                f"baseline {window_key} mismatch: report has {actual[window_key]}, baseline has {b_win}"
            )

    for cfg_key in (
        "engine_mode",
        "scale",
        "msaa",
        "widescreen",
        "texture_pack_active",
        "texture_pack_overrides",
    ):
        if cfg_key not in baseline:
            failures.append(f"baseline missing {cfg_key} (regenerate baseline)")
        elif (
            type(actual[cfg_key]) is not type(baseline[cfg_key])
            or actual[cfg_key] != baseline[cfg_key]
        ):
            failures.append(
                f"baseline config mismatch on {cfg_key}: report has {actual[cfg_key]!r}, "
                f"baseline has {baseline[cfg_key]!r}"
            )
    for host_key in ("platform", "gpu_backend"):
        host = baseline.get(host_key)
        if not isinstance(host, str) or not host.strip():
            failures.append(f"baseline missing valid {host_key} (regenerate baseline)")
        elif actual[host_key] != host:
            failures.append(
                f"baseline {host_key} mismatch: report has {actual[host_key]!r}, "
                f"baseline has {host!r}"
            )

    if baseline.get("emulation_cpu_ms") is None:
        failures.append("baseline missing emulation_cpu_ms (regenerate baseline)")
    elif actual.get("emulation_cpu_ms") is None:
        failures.append("actual report missing emulation_cpu_ms")

    # Bind regional target_hz strictly against baseline.
    base_hz = baseline.get("target_hz")
    if type(base_hz) is not int or base_hz not in APM.REGIONAL_TARGETS:
        failures.append("baseline missing valid target_hz (regenerate baseline)")
    elif actual_metrics["target_hz"] != base_hz:
        failures.append(
            f"baseline target_hz mismatch: report has {actual_metrics['target_hz']}Hz, "
            f"baseline has {base_hz}Hz"
        )

    # Always enforce unconditional absolute product gates alongside baseline comparison
    # (including active audio ceiling even if a baseline had non-zero underruns).
    abs_kinds_emitted: set[str] = set()
    for finding in abs_findings:
        abs_kinds_emitted.add(finding.kind)
        if finding.kind == "active_audio_underrun":
            failures.append(
                f"{finding.message} "
                f"(audio_underrun_slots={actual['audio_underrun_slots']}, "
                f"audio_idle_silence_ms={actual['audio_idle_silence_ms']})"
            )
        else:
            failures.append(finding.message)

    base_validation_errors = APM.validate_metrics_input(
        baseline, is_baseline=True, require_mean=True
    )
    if base_validation_errors:
        for err in base_validation_errors:
            failures.append(f"malformed baseline: {err}")
        base_metrics = None
    else:
        try:
            base_metrics = APM.compute_metrics(
                baseline,
                target_hz=base_hz,
                thresholds=metric_thresholds,
                is_baseline=True,
            )
        except (ValueError, KeyError, TypeError) as exc:
            failures.append(f"malformed baseline metrics: {exc}")
            base_metrics = None

    if base_metrics is not None:
        rel_findings = APM.evaluate_relative_gates(
            actual_metrics,
            base_metrics,
            metric_thresholds,
            check_mean=True,
        )
        for finding in rel_findings:
            if finding.kind == "active_audio_underrun":
                failures.append(
                    f"{finding.message} "
                    f"(total_underrun_slots={actual['audio_underrun_slots']}, "
                    f"audio_idle_silence_ms={actual['audio_idle_silence_ms']})"
                )
            else:
                failures.append(finding.message)

    # Deterministic 1x native and 4x/HD picture hashes at pinned fields (B6).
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

    base_hd_pins = baseline.get("hd_pin_hashes") or {}
    actual_hd_pins = actual.get("hd_pin_hashes") or {}
    for field_key, expected_hash in sorted(base_hd_pins.items()):
        if expected_hash is None:
            continue
        got_hash = actual_hd_pins.get(field_key)
        if got_hash != expected_hash:
            failures.append(
                f"hd_pin_hashes[{field_key}] mismatch: got {got_hash!r}, baseline {expected_hash!r}"
            )

    return failures


def extract_baseline_entry(
    report: Mapping[str, Any],
    *,
    target_hz: int | None = None,
    thresholds: Thresholds | None = None,
) -> dict[str, Any]:
    metric_thresholds = thresholds.to_metric_thresholds() if thresholds is not None else None
    metrics = APM.compute_metrics(report, target_hz=target_hz, thresholds=metric_thresholds)
    return {
        "metrics_schema": metrics["metrics_schema"],
        "metrics_version": metrics["metrics_version"],
        "target_hz": metrics["target_hz"],
        "platform": report["platform"],
        "gpu_backend": report["gpu_backend"],
        "engine_mode": report["engine_mode"],
        "execution_lane": report["execution_lane"],
        "effective_cpu_lane": metrics["effective_cpu_lane"],
        "rom_sha256": report["rom_sha256"],
        "play_script_sha256": report["play_script_sha256"],
        "scale": report["scale"],
        "msaa": report["msaa"],
        "widescreen": report["widescreen"],
        "texture_pack_active": report["texture_pack_active"],
        "texture_pack_overrides": report["texture_pack_overrides"],
        "play_start_field": report["play_start_field"],
        "play_end_field": report["play_end_field"],
        "fields_run": report["fields_run"],
        "unique_presents": report["unique_presents"],
        "submitted_presents": report["submitted_presents"],
        "submission_coverage": metrics["submission_coverage"],
        "emulation_ms": report["emulation_ms"],
        "emulation_cpu_ms": report["emulation_cpu_ms"],
        "wall_ms": report["wall_ms"],
        "native_instructions": report["native_instructions"],
        "play_native_instructions": report["play_native_instructions"],
        "play_non_idle_instructions": report["play_non_idle_instructions"],
        "play_native_share": report["play_native_share"],
        "non_idle_native_share": report["non_idle_native_share"],
        "hd_fields": report["hd_fields"],
        "hd_per_field": metrics["hd_per_field"],
        "hd_per_submission": metrics["hd_per_submission"],
        "hd_sd_switches": report["hd_sd_switches"],
        "ws_fields": report["ws_fields"],
        "ws_per_field": metrics["ws_per_field"],
        "ws_per_submission": metrics["ws_per_submission"],
        "audio_active_underrun_slots": report["audio_active_underrun_slots"],
        "audio_underrun_slots": report["audio_underrun_slots"],
        "audio_idle_silence_ms": report["audio_idle_silence_ms"],
        "product_verdict": metrics["product_verdict"],
        "pin_hashes": report["pin_hashes"],
        "hd_pin_hashes": report["hd_pin_hashes"],
    }


def load_baseline(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_object_pairs)
    if not isinstance(data, dict) or data.get("schema") != BASELINE_SCHEMA_V1:
        raise ValueError(f"{path}: expected baseline schema {BASELINE_SCHEMA_V1!r}")
    if not isinstance(data.get("scenes"), dict):
        raise ValueError(f"{path}: baseline missing `scenes` map")
    return data


def verify_receipt(
    receipt: Any,
    scenes: Sequence[SceneSpec],
    thresholds: Thresholds,
    baseline_data: Mapping[str, Any] | None = None,
    expected_engine_sha: str | None = None,
    require_clean: bool = True,
    allow_no_audio: bool = False,
) -> tuple[bool, list[str]]:
    """Re-verify a saved scorecard summary or single-scene report receipt against
    exact engine revision, ROM, play-script, visibility/focus, audio, and baseline gates."""
    failures: list[str] = []
    if not isinstance(receipt, Mapping):
        return False, [f"malformed receipt: expected JSON object, got {type(receipt).__name__}"]

    seen_scene_ids: set[str] = set()
    for scene in scenes:
        validate_scene_id(scene.scene_id, "verify_receipt")
        if scene.scene_id in seen_scene_ids:
            return False, [f"{scene.scene_id}: duplicate scene id in requested scenes list"]
        seen_scene_ids.add(scene.scene_id)

    baseline_scenes = baseline_data.get("scenes", {}) if baseline_data else {}
    schema = receipt.get("schema")

    reports_by_id: dict[str, list[Any]] = {}
    if schema == SUMMARY_SCHEMA_V1:
        if receipt.get("status") != "pass":
            failures.append(f"receipt status is not 'pass' (got {receipt.get('status')!r})")
        entries = receipt.get("scenes")
        if not isinstance(entries, list):
            return False, ["malformed summary receipt: `scenes` must be a list"]
        for entry in entries:
            if not isinstance(entry, Mapping):
                failures.append("malformed scene entry in receipt")
                continue
            sid = entry.get("id")
            if not isinstance(sid, str):
                failures.append("scene entry missing string `id`")
                continue
            try:
                validate_scene_id(sid, "receipt")
            except ValueError as exc:
                failures.append(str(exc))
                continue
            if sid in reports_by_id:
                failures.append(f"{sid}: duplicate scene entry in receipt")
            if entry.get("status") != "pass":
                failures.append(f"{sid}: receipt scene status is {entry.get('status')!r}")
            reports_by_id.setdefault(sid, []).append(entry.get("report"))
    elif schema == REPORT_SCHEMA_V1:
        if len(scenes) != 1:
            return (
                False,
                [
                    f"single-report receipt requires a 1-scene list, got {len(scenes)} scenes"
                ],
            )
        reports_by_id[scenes[0].scene_id] = [receipt]
    else:
        return (
            False,
            [
                f"unexpected receipt schema {schema!r} "
                f"(expected {SUMMARY_SCHEMA_V1!r} or {REPORT_SCHEMA_V1!r})"
            ],
        )

    for scene in scenes:
        scene_thresholds = thresholds.with_overrides(scene.thresholds)
        if scene.scene_id not in reports_by_id:
            failures.append(f"{scene.scene_id}: missing from receipt")
            continue
        for rep in reports_by_id[scene.scene_id]:
            scene_failures = validate_report(
                rep,
                scene,
                scene_thresholds,
                require_clean=require_clean,
                allow_no_audio=allow_no_audio,
                expected_engine_sha=expected_engine_sha,
            )
            base_entry = baseline_scenes.get(scene.scene_id)
            if baseline_data is not None and base_entry is None:
                scene_failures.append(f"scene {scene.scene_id!r} absent from baseline")
            elif not scene_failures:
                scene_failures.extend(
                    compare_against_baseline(
                        rep,
                        base_entry,
                        scene_thresholds,
                        target_hz=scene.target_hz,
                    )
                )
            for msg in scene_failures:
                failures.append(f"{scene.scene_id}: {msg}")

    return (not failures), failures


def run_suite(
    app_cmd: Sequence[str],
    scenes: Sequence[SceneSpec],
    thresholds: Thresholds,
    baseline_data: Mapping[str, Any] | None = None,
    reports_dir: Path | None = None,
    profile_dir: Path | None = None,
    require_clean: bool = False,
    expected_engine_sha: str | None = None,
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
                "expected_engine_sha": expected_engine_sha,
                "scenes": [],
                "failures": [quiet_detail],
            },
        )

    seen_ids: set[str] = set()
    for scene in scenes:
        validate_scene_id(scene.scene_id, "run_suite")
        if scene.scene_id in seen_ids:
            raise ValueError(f"run_suite: duplicate scene id {scene.scene_id!r}")
        seen_ids.add(scene.scene_id)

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

            report_obj: Any = None
            report_loaded = False
            if not report_path.is_file():
                scene_failures.append(f"missing play report at {report_path}")
            else:
                try:
                    report_obj = json.loads(
                        report_path.read_text(encoding="utf-8"),
                        object_pairs_hook=_unique_object_pairs,
                    )
                    report_loaded = True
                except Exception as exc:
                    scene_failures.append(f"unreadable JSON report {report_path}: {exc}")

            if report_loaded:
                if not isinstance(report_obj, dict):
                    scene_failures.append(
                        f"malformed play report: expected JSON object, got {type(report_obj).__name__}"
                    )
                else:
                    raw_reports[scene.scene_id] = report_obj
                    scene_failures.extend(
                        validate_report(
                            report_obj,
                            scene,
                            scene_thresholds,
                            require_clean=require_clean,
                            allow_no_audio=allow_no_audio,
                            expected_engine_sha=expected_engine_sha,
                        )
                    )
                    base_entry = baseline_scenes.get(scene.scene_id)
                    if baseline_data is not None and base_entry is None:
                        scene_failures.append(
                            f"scene {scene.scene_id!r} absent from baseline (refresh baseline or remove scene)"
                        )
                    elif not scene_failures:
                        scene_failures.extend(
                            compare_against_baseline(
                                report_obj,
                                base_entry,
                                scene_thresholds,
                                target_hz=scene.target_hz,
                            )
                        )

            scene_metrics: dict[str, Any] | None = None
            if report_loaded and isinstance(report_obj, dict) and not scene_failures:
                scene_metrics = APM.compute_metrics(
                    report_obj,
                    target_hz=scene.target_hz,
                    thresholds=scene_thresholds.to_metric_thresholds(),
                )
            elif report_loaded and isinstance(report_obj, dict):
                try:
                    scene_metrics = APM.compute_metrics(
                        report_obj,
                        target_hz=scene.target_hz,
                        thresholds=scene_thresholds.to_metric_thresholds(),
                    )
                except (ValueError, KeyError, TypeError):
                    scene_metrics = None

            for f in scene_failures:
                all_failures.append(f"{scene.scene_id}: {f}")

            scene_results.append(
                {
                    "id": scene.scene_id,
                    "status": "pass" if not scene_failures else "fail",
                    "elapsed_secs": elapsed,
                    "report_path": str(report_path) if reports_dir is not None else None,
                    "report": report_obj if isinstance(report_obj, dict) else None,
                    "metrics": scene_metrics,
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
        "expected_engine_sha": expected_engine_sha,
        "scenes": scene_results,
        "failures": all_failures,
        "_raw_reports": raw_reports,
    }
    return (not all_failures), summary


def write_baseline_file(
    path: Path,
    raw_reports: Mapping[str, Mapping[str, Any]],
    *,
    scenes: Sequence[SceneSpec] | None = None,
    thresholds: Thresholds | None = None,
) -> None:
    if not raw_reports:
        raise ValueError("cannot write empty baseline")
    scenes_by_id = {s.scene_id: s for s in (scenes or ())}
    first = next(iter(raw_reports.values()))
    base_thresholds = thresholds or Thresholds()
    baseline_scenes: dict[str, dict[str, Any]] = {}
    for sid, rep in sorted(raw_reports.items()):
        scene = scenes_by_id.get(sid)
        scene_hz = scene.target_hz if scene is not None else None
        scene_thr = base_thresholds.with_overrides(scene.thresholds) if scene is not None else base_thresholds
        baseline_scenes[sid] = extract_baseline_entry(
            rep, target_hz=scene_hz, thresholds=scene_thr
        )
    payload = {
        "schema": BASELINE_SCHEMA_V1,
        "platform": first["platform"],
        "gpu_backend": first["gpu_backend"],
        "engine_sha": first["engine_sha"],
        "scenes": baseline_scenes,
    }
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + f".tmp.{os.getpid()}")
    tmp.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def _synthetic_report(
    rom_sha256: str = "b" * 64,
    script_sha256: str = "c" * 64,
    engine_sha: str = "a" * 40,
    engine_mode: str = DEFAULT_ENGINE_MODE,
    **overrides: Any,
) -> dict[str, Any]:
    if engine_mode == "native":
        lane_fields: dict[str, Any] = {
            "engine_mode": "native",
            "execution_lane": "native-overlays",
            "native_instructions": 912_000,
            "play_native_instructions": 760_000,
            "dynamic_instructions": 38_000,
            "play_native_share": round(760_000 / 790_000, 6),
            "non_idle_native_share": round(912_000 / 950_000, 6),
            "native_by_origin": {"proven_resident": 700_000, "proven_overlay": 212_000},
        }
    elif engine_mode == "dynamic":
        lane_fields = {
            "engine_mode": "dynamic",
            "execution_lane": "dynamic",
            "native_instructions": 0,
            "play_native_instructions": 0,
            "dynamic_instructions": 950_000,
            "play_native_share": 0.0,
            "non_idle_native_share": 0.0,
            "native_by_origin": {},
        }
    else:
        raise ValueError(f"unsupported synthetic engine_mode {engine_mode!r}")

    base: dict[str, Any] = {
        "schema": REPORT_SCHEMA_V1,
        "outcome": "completed",
        "engine_sha": engine_sha,
        "dirty": False,
        "build_stamped": True,
        "platform": "macos",
        "arch": "aarch64",
        "gpu_backend": "metal",
        "gpu_adapter": "Synthetic GPU",
        "active_renderer": "wgpu",
        **lane_fields,
        "rom_sha256": rom_sha256,
        "play_script_sha256": script_sha256,
        "input_provenance": "stamped script",
        "scale": 4,
        "msaa": "4x",
        "widescreen": "16:9",
        "texture_pack_active": False,
        "texture_pack_overrides": 0,
        "target_fields": 300,
        "play_start_field": 60,
        "play_end_field": 300,
        "fields_run": 300,
        "unique_presents": 180,
        "submitted_presents": 300,
        "window_visible_all_seconds": True,
        "occluded_fields": 0,
        "occlusion_transitions": 0,
        "unfocused_fields": 0,
        "focus_loss_transitions": 0,
        "emulation_ms": {"p50": 4.0, "p95": 5.5, "max": 7.0, "mean": 4.2},
        "emulation_cpu_ms": {"p50": 3.5, "p95": 4.8, "max": 6.0, "mean": 3.6},
        "wall_ms": {"p50": 16.67, "p95": 17.2, "max": 18.5, "worst_second_fps": 59.8},
        "canonical_instructions": 1_000_000,
        "batched_idle_instructions": 50_000,
        "play_non_idle_instructions": 790_000,
        "idle_instructions": 50_000,
        "non_idle_instructions": 950_000,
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
        "audio_unobserved_underrun_slots": 0,
        "audio_observation_drops": 0,
        "pin_hashes": {"60": "1111222233334444", "180": "5555666677778888"},
        "hd_pin_hashes": {"60": "aaaa222233334444", "180": "bbbb666677778888"},
    }
    base.update(overrides)
    return base


def run_self_test() -> int:
    """Prove clean runs pass and every planted regression/disturbance/bypass fails loudly."""
    thresholds = Thresholds()
    expected_sha = "a" * 40
    with tempfile.TemporaryDirectory(prefix="fn64-check-app-play-selftest-") as td:
        root = Path(td)
        rom_path = root / "synthetic.z64"
        rom_bytes = b"\x80\x37\x12\x40" + b"\x00" * 60
        rom_path.write_bytes(rom_bytes)
        rom_sha = compute_normalized_rom_sha256(rom_path)

        script_path = root / "synthetic.play.json"
        script_path.write_text(json.dumps([[0, 0, 0]] * 300), encoding="utf-8")
        script_sha = compute_file_sha256(script_path)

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
                            "play_window_start": 60,
                            "pin_fields": [60, 180],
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
        assert scenes[0].engine_mode == "dynamic", "Decision #30: omitted engine_mode must default to 'dynamic'"
        assert scenes[0].expected_rom_sha256 == rom_sha
        assert scenes[0].expected_script_sha256 == script_sha
        # Explicit --expected-engine-mode overrides manifest default/value cleanly.
        native_override_scenes = load_scenes(scenes_path, expected_engine_mode="native")
        assert native_override_scenes[0].engine_mode == "native"
        native_manifest_path = root / "scenes-native.json"
        native_manifest_path.write_text(
            json.dumps(
                {
                    "schema": SCENES_SCHEMA_V1,
                    "scenes": [
                        {
                            "id": "synthetic_hd_ws",
                            "rom": "synthetic.z64",
                            "play_script": "synthetic.play.json",
                            "fields": 300,
                            "play_window_start": 60,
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
        assert load_scenes(native_manifest_path)[0].engine_mode == "native"
        assert load_scenes(native_manifest_path, expected_engine_mode="dynamic")[0].engine_mode == "dynamic"
        # Explicit JSON `"engine_mode": null` MUST be rejected loudly (never silently defaulted).
        null_mode_path = root / "scenes-null-mode.json"
        null_mode_path.write_text(
            json.dumps(
                {
                    "schema": SCENES_SCHEMA_V1,
                    "scenes": [
                        {
                            "id": "null_mode",
                            "rom": "synthetic.z64",
                            "play_script": "synthetic.play.json",
                            "engine_mode": None,
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )
        try:
            load_scenes(null_mode_path)
            raise AssertionError("explicit null engine_mode was not rejected!")
        except ValueError:
            pass
        # Conflicting extra_args=["--no-native"] under engine_mode="native" MUST be rejected before launch.
        conflict_path = root / "scenes-conflict.json"
        conflict_path.write_text(
            json.dumps(
                {
                    "schema": SCENES_SCHEMA_V1,
                    "scenes": [
                        {
                            "id": "conflict_scene",
                            "rom": "synthetic.z64",
                            "play_script": "synthetic.play.json",
                            "extra_args": ["--no-native"],
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )
        assert load_scenes(conflict_path)[0].engine_mode == "dynamic"
        try:
            load_scenes(conflict_path, expected_engine_mode="native")
            raise AssertionError("conflicting --no-native with expected_engine_mode='native' was not rejected!")
        except ValueError:
            pass
        try:
            build_app_command(
                ["fn64"],
                dataclasses.replace(scenes[0], engine_mode="native", extra_args=("--no-native",)),
                root / "conflict.json",
                None,
            )
            raise AssertionError("build_app_command failed to reject native + --no-native!")
        except ValueError:
            pass

        # C1: Verify fn64.flagship.v1 panel loading (both base + optional pack, default dynamic + opt-in native).
        pack_dir = root / "pack_dir"
        pack_dir.mkdir()
        flagship_path = root / "flagship.json"
        flagship_path.write_text(
            json.dumps(
                {
                    "schema": FLAGSHIP_PANEL_SCHEMA_V1,
                    "scenes": {
                        rom_sha: {
                            "rom": "synthetic.z64",
                            "script": "synthetic.play.json",
                            "pins": [60, 120, 180, 240, 300],
                            "pack": "pack_dir",
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        flagship_scenes = load_scenes(flagship_path)
        assert len(flagship_scenes) == 2
        assert flagship_scenes[0].scene_id == rom_sha
        assert flagship_scenes[0].engine_mode == "dynamic"
        assert flagship_scenes[1].engine_mode == "dynamic"
        assert flagship_scenes[0].play_window_start == 60
        assert flagship_scenes[0].fields == 300
        assert flagship_scenes[0].pin_fields == (60, 120, 180, 240, 300)
        fl_cmd0 = build_app_command(["fn64"], flagship_scenes[0], root / "r.json", None)
        assert "--hd-textures" in fl_cmd0 and "--no-native" in fl_cmd0
        assert flagship_scenes[1].scene_id == f"{rom_sha}_pack"
        fl_cmd1 = build_app_command(["fn64"], flagship_scenes[1], root / "r2.json", None)
        assert "--hd-texture-pack" in fl_cmd1 and "--no-native" in fl_cmd1
        flagship_native = load_scenes(flagship_path, expected_engine_mode="native")
        assert all(s.engine_mode == "native" for s in flagship_native)
        assert "--no-native" not in build_app_command(["fn64"], flagship_native[0], root / "r3.json", None)
        # Never duplicate --no-native when already supplied in extra_args.
        dedup_scene = dataclasses.replace(scenes[0], extra_args=("--no-native",))
        assert build_app_command(["fn64"], dedup_scene, root / "r4.json", None).count("--no-native") == 1

        # C2: Unsafe scene IDs (path traversal / separators) must be rejected loudly.
        for bad_id in ("../escape", "a/b", "a\\b", ".", "..", "scene..bad", " bad"):
            try:
                validate_scene_id(bad_id, "self-test")
                raise AssertionError(f"unsafe scene_id {bad_id!r} was not rejected!")
            except ValueError:
                pass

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

        def make_report(**overrides: Any) -> dict[str, Any]:
            params: dict[str, Any] = {
                "rom_sha256": rom_sha,
                "script_sha256": script_sha,
                "engine_sha": expected_sha,
            }
            params.update(overrides)
            return _synthetic_report(**params)

        # 1. Clean baseline write + pass check + receipt verification.
        clean = make_report()
        mock_payload_file.write_text(json.dumps(clean), encoding="utf-8")
        ok, summary = run_suite(
            app_cmd,
            scenes,
            thresholds,
            require_clean=True,
            expected_engine_sha=expected_sha,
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
            "--play-window-start",
            "60",
            "--play-pin-fields",
            "60,180",
            "--render-scale",
            "4x",
            "--widescreen-mode",
            "16:9",
            "--no-native",
        ):
            assert expected_flag in recorded_argv, f"missing CLI flag {expected_flag}: {recorded_argv}"

        baseline_path = root / "baseline.json"
        write_baseline_file(baseline_path, summary["_raw_reports"])
        baseline = load_baseline(baseline_path)
        assert "emulation_cpu_ms" in baseline["scenes"]["synthetic_hd_ws"]
        assert "hd_pin_hashes" in baseline["scenes"]["synthetic_hd_ws"]

        # Verify receipt passes for matching revision and fails for wrong revision/ROM/script (B7).
        clean_receipt = {k: v for k, v in summary.items() if k != "_raw_reports"}
        receipt_path = root / "summary.receipt.json"
        receipt_path.write_text(json.dumps(clean_receipt), encoding="utf-8")
        assert (
            main(
                [
                    "--verify-receipt",
                    str(receipt_path),
                    "--scenes",
                    str(scenes_path),
                    "--baseline",
                    str(baseline_path),
                    "--expected-engine-sha",
                    expected_sha,
                ]
            )
            == 0
        ), "CLI --verify-receipt failed on valid receipt"
        bad_rev_ok, bad_rev_failures = verify_receipt(
            clean_receipt,
            scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha="f" * 40,
            require_clean=True,
        )
        assert not bad_rev_ok and any("engine_sha mismatch" in m for m in bad_rev_failures)
        tampered_rom_receipt = json.loads(json.dumps(clean_receipt))
        tampered_rom_receipt["scenes"][0]["report"]["rom_sha256"] = "d" * 64
        bad_rom_ok, bad_rom_failures = verify_receipt(
            tampered_rom_receipt,
            scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not bad_rom_ok and any("rom_sha256 mismatch" in m for m in bad_rom_failures)
        tampered_script_receipt = json.loads(json.dumps(clean_receipt))
        tampered_script_receipt["scenes"][0]["report"]["play_script_sha256"] = "e" * 64
        bad_script_ok, bad_script_failures = verify_receipt(
            tampered_script_receipt,
            scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not bad_script_ok and any("play_script_sha256 mismatch" in m for m in bad_script_failures)

        # Idle AI silence gap with 0 active underruns MUST PASS (never falsely fails).
        idle_gap_report = make_report(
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
            expected_engine_sha=expected_sha,
            host_sampler=quiet_sampler,
        )
        assert ok, f"idle-silence run should pass with 0 active underruns: {summary['failures']}"

        # 2. Planted regressions, bypasses, & malformed reports MUST ALL FAIL LOUDLY.
        planted_raw_cases: list[tuple[str, str, Callable[[], tuple[float | None, str]], str]] = [
            (
                "planted_null_json_report",
                "null",
                quiet_sampler,
                "expected JSON object, got NoneType",
            ),
            (
                "planted_array_json_report",
                "[]",
                quiet_sampler,
                "expected JSON object, got list",
            ),
            (
                "planted_nan_share",
                json.dumps(make_report()).replace(
                    '"play_native_share": 0.0',
                    '"play_native_share": NaN',
                ),
                quiet_sampler,
                "play_native_share out of range",
            ),
        ]

        planted_cases: list[tuple[str, dict[str, Any], Callable[[], tuple[float | None, str]], str]] = [
            (
                "planted_10pct_wall_slowdown",
                make_report(
                    emulation_ms={"p50": 4.40, "p95": 6.05, "max": 7.70, "mean": 4.62}
                ),
                quiet_sampler,
                "emulation_ms.p50 regressed",
            ),
            (
                "planted_10pct_cpu_only_slowdown",
                make_report(
                    emulation_cpu_ms={"p50": 3.85, "p95": 5.28, "max": 6.60, "mean": 3.96}
                ),
                quiet_sampler,
                "emulation_cpu_ms.p50 regressed",
            ),
            (
                "planted_missing_cpu_timing",
                make_report(emulation_cpu_ms=None),
                quiet_sampler,
                "malformed emulation_cpu_ms",
            ),
            (
                "planted_share_gt_one",
                make_report(play_native_share=1.5),
                quiet_sampler,
                "play_native_share out of range",
            ),
            (
                "planted_negative_underrun",
                make_report(audio_active_underrun_slots=-5),
                quiet_sampler,
                "non-integer or negative counter",
            ),
            (
                "planted_zero_audio_callbacks",
                make_report(audio_callbacks=0),
                quiet_sampler,
                "audio_callbacks is 0",
            ),
            (
                "planted_missing_instruction_counters",
                {k: v for k, v in make_report().items() if k != "canonical_instructions"},
                quiet_sampler,
                "report missing required keys",
            ),
            (
                "planted_active_audio_underrun",
                make_report(
                    audio_underrun_slots=64,
                    audio_underrun_ms=0.667,
                    audio_active_underrun_slots=64,
                ),
                quiet_sampler,
                "audio_active_underrun_slots regressed",
            ),
            (
                "planted_audio_observation_drops",
                make_report(audio_observation_drops=2),
                quiet_sampler,
                "audio_observation_drops=2",
            ),
            (
                "planted_audio_unobserved_slots",
                make_report(
                    audio_underrun_slots=16,
                    audio_active_underrun_slots=16,
                    audio_unobserved_underrun_slots=16,
                ),
                quiet_sampler,
                "audio_unobserved_underrun_slots=16",
            ),
            (
                "planted_hd_drop",
                make_report(hd_fields=240),
                quiet_sampler,
                "hd_share dropped",
            ),
            (
                "planted_hd_sd_switch_spike",
                make_report(hd_sd_switches=5),
                quiet_sampler,
                "hd_sd_switches increased",
            ),
            (
                "planted_widescreen_drop",
                make_report(ws_fields=240),
                quiet_sampler,
                "ws_share dropped",
            ),
            (
                "planted_occluded_window",
                make_report(
                    window_visible_all_seconds=False,
                    occluded_fields=12,
                    occlusion_transitions=2,
                ),
                quiet_sampler,
                "window_visible_all_seconds is false",
            ),
            (
                "planted_focus_loss_without_occlusion",
                make_report(
                    window_visible_all_seconds=False,
                    unfocused_fields=3,
                    focus_loss_transitions=1,
                ),
                quiet_sampler,
                "window lost foreground focus",
            ),
            (
                "planted_unique_gt_submitted_presents",
                make_report(unique_presents=180, submitted_presents=1),
                quiet_sampler,
                "unique_presents=180 > submitted_presents=1",
            ),
            (
                "planted_disturbed_busy_host",
                make_report(),
                busy_sampler,
                "host is busy/disturbed",
            ),
            (
                "planted_disturbed_wall_stall",
                make_report(
                    wall_ms={"p50": 16.67, "p95": 17.5, "max": 260.0, "worst_second_fps": 59.5}
                ),
                quiet_sampler,
                "disturbed run detected",
            ),
            (
                "planted_1x_pin_hash_drift",
                make_report(
                    pin_hashes={"60": "deadbeefcafebabe", "180": "5555666677778888"}
                ),
                quiet_sampler,
                "pin_hashes[60] mismatch",
            ),
            (
                "planted_4x_hd_pin_hash_drift",
                make_report(
                    hd_pin_hashes={"60": "deadbeefcafebabe", "180": "bbbb666677778888"}
                ),
                quiet_sampler,
                "hd_pin_hashes[60] mismatch",
            ),
            (
                "planted_engine_mode_mismatch",
                make_report(engine_mode="native"),
                quiet_sampler,
                "engine_mode mismatch",
            ),
            (
                "planted_dynamic_mode_nonzero_native_instructions",
                make_report(
                    engine_mode="dynamic",
                    execution_lane="dynamic",
                    native_instructions=1_000,
                    play_native_instructions=500,
                    dynamic_instructions=949_000,
                    play_native_share=round(500 / 790_000, 6),
                    non_idle_native_share=round(1_000 / 950_000, 6),
                    native_by_origin={"proven_resident": 1_000},
                ),
                quiet_sampler,
                "dynamic mode reported non-zero native instructions",
            ),
            (
                "planted_dynamic_contradictory_native_by_origin",
                make_report(
                    engine_mode="dynamic",
                    execution_lane="dynamic",
                    native_instructions=0,
                    play_native_instructions=0,
                    native_by_origin={"proven_resident": 1_000},
                ),
                quiet_sampler,
                "native_by_origin conservation mismatch",
            ),
            (
                "planted_dynamic_mode_native_lane",
                make_report(engine_mode="dynamic", execution_lane="native-overlays"),
                quiet_sampler,
                "inconsistent execution_lane 'native-overlays'",
            ),
            (
                "planted_wrong_engine_sha",
                make_report(engine_sha="e" * 40),
                quiet_sampler,
                "engine_sha mismatch",
            ),
            (
                "planted_wrong_rom_sha",
                make_report(rom_sha256="d" * 64),
                quiet_sampler,
                "rom_sha256 mismatch",
            ),
            (
                "planted_wrong_script_sha",
                make_report(play_script_sha256="f" * 64),
                quiet_sampler,
                "play_script_sha256 mismatch",
            ),
            (
                "planted_truncated_play_window",
                make_report(play_end_field=60),
                quiet_sampler,
                "truncated play window: play_end_field=60 != fields_run=300",
            ),
            (
                "planted_dirty_build",
                make_report(dirty=True),
                quiet_sampler,
                "build is dirty",
            ),
        ]

        # R2-1, R2-3, R2-4 explicit dual-path (strict run_suite + verify_receipt) proofs.
        # 1. Truncated play window (60..60) must fail in verify_receipt too (R2-1).
        trunc_receipt = json.loads(json.dumps(clean_receipt))
        trunc_receipt["scenes"][0]["report"]["play_end_field"] = 60
        trunc_ok, trunc_failures = verify_receipt(
            trunc_receipt,
            scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not trunc_ok and any("truncated play window" in m for m in trunc_failures), (
            f"truncated play window receipt should fail: {trunc_failures}"
        )

        # 2. Baseline play-window mismatch (scene + report use start=120 vs baseline start=60) (R2-1).
        shifted_scenes = [dataclasses.replace(scenes[0], play_window_start=120)]
        shifted_report = make_report(play_start_field=120)
        mock_payload_file.write_text(json.dumps(shifted_report), encoding="utf-8")
        win_ok, win_summary = run_suite(
            app_cmd,
            shifted_scenes,
            thresholds,
            baseline_data=baseline,
            require_clean=True,
            expected_engine_sha=expected_sha,
            host_sampler=quiet_sampler,
        )
        assert not win_ok and any("baseline play_start_field mismatch" in m for m in win_summary["failures"])
        shifted_receipt = json.loads(json.dumps(clean_receipt))
        shifted_receipt["scenes"][0]["report"] = shifted_report
        win_rec_ok, win_rec_failures = verify_receipt(
            shifted_receipt,
            shifted_scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not win_rec_ok and any("baseline play_start_field mismatch" in m for m in win_rec_failures)

        # Dynamic receipt with contradictory native_by_origin (0 native_instructions + proven_resident=1000)
        # MUST fail verify_receipt AND APM.compute_metrics loudly.
        bad_origin_receipt = json.loads(json.dumps(clean_receipt))
        bad_origin_receipt["scenes"][0]["report"]["native_by_origin"] = {"proven_resident": 1_000}
        bo_ok, bo_failures = verify_receipt(
            bad_origin_receipt,
            scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not bo_ok and any("native_by_origin conservation mismatch" in m for m in bo_failures), bo_failures
        bo_metrics = APM.compute_metrics(bad_origin_receipt["scenes"][0]["report"])
        assert bo_metrics["cpu_lane_consistent"] is False and bo_metrics["product_verdict"] == "fail"

        # 3. Impossible play-window dynamic count conservation in verify_receipt (R2-1, native mode).
        native_clean = make_report(engine_mode="native")
        native_baseline_path = root / "native-baseline.json"
        write_baseline_file(
            native_baseline_path,
            {native_override_scenes[0].scene_id: native_clean},
            scenes=native_override_scenes,
            thresholds=thresholds,
        )
        native_baseline = load_baseline(native_baseline_path)
        bad_cons_receipt = json.loads(json.dumps(clean_receipt))
        bad_cons_receipt["scenes"][0]["report"] = make_report(
            engine_mode="native",
            native_instructions=920_000,
            dynamic_instructions=30_000,
            non_idle_native_share=round(920_000 / 950_000, 6),
            play_native_instructions=760_000,
            play_non_idle_instructions=800_000,
            play_native_share=0.95,
            native_by_origin={"proven_resident": 700_000, "proven_overlay": 220_000},
        )
        cons_ok, cons_failures = verify_receipt(
            bad_cons_receipt,
            native_override_scenes,
            thresholds,
            baseline_data=native_baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not cons_ok and any("play-window dynamic conservation mismatch" in m for m in cons_failures)

        # 4. Baseline replacement ROM (scene + report switch to ROM B while baseline stays ROM A) (R2-3).
        rom_b_path = root / "replacement.z64"
        rom_b_path.write_bytes(b"\x80\x37\x12\x40" + b"\x11" * 60)
        rom_b_sha = compute_normalized_rom_sha256(rom_b_path)
        assert rom_b_sha != rom_sha
        rom_b_scenes = [
            dataclasses.replace(scenes[0], rom=rom_b_path, expected_rom_sha256=rom_b_sha)
        ]
        rom_b_report = make_report(rom_sha256=rom_b_sha)
        mock_payload_file.write_text(json.dumps(rom_b_report), encoding="utf-8")
        rom_rep_ok, rom_rep_summary = run_suite(
            app_cmd,
            rom_b_scenes,
            thresholds,
            baseline_data=baseline,
            require_clean=True,
            expected_engine_sha=expected_sha,
            host_sampler=quiet_sampler,
        )
        assert not rom_rep_ok and any("baseline rom_sha256 mismatch" in m for m in rom_rep_summary["failures"])
        rom_b_receipt = json.loads(json.dumps(clean_receipt))
        rom_b_receipt["scenes"][0]["report"] = rom_b_report
        rom_b_rec_ok, rom_b_rec_failures = verify_receipt(
            rom_b_receipt,
            rom_b_scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not rom_b_rec_ok and any("baseline rom_sha256 mismatch" in m for m in rom_b_rec_failures)

        # 5. Baseline replacement script (scene + report switch to script B while baseline stays script A) (R2-3).
        script_b_path = root / "replacement.play.json"
        script_b_path.write_text(json.dumps([[1, 0, 0]] * 300), encoding="utf-8")
        script_b_sha = compute_file_sha256(script_b_path)
        assert script_b_sha != script_sha
        script_b_scenes = [
            dataclasses.replace(
                scenes[0], play_script=script_b_path, expected_script_sha256=script_b_sha
            )
        ]
        script_b_report = make_report(script_sha256=script_b_sha)
        mock_payload_file.write_text(json.dumps(script_b_report), encoding="utf-8")
        scr_rep_ok, scr_rep_summary = run_suite(
            app_cmd,
            script_b_scenes,
            thresholds,
            baseline_data=baseline,
            require_clean=True,
            expected_engine_sha=expected_sha,
            host_sampler=quiet_sampler,
        )
        assert not scr_rep_ok and any(
            "baseline play_script_sha256 mismatch" in m for m in scr_rep_summary["failures"]
        )
        script_b_receipt = json.loads(json.dumps(clean_receipt))
        script_b_receipt["scenes"][0]["report"] = script_b_report
        scr_b_rec_ok, scr_b_rec_failures = verify_receipt(
            script_b_receipt,
            script_b_scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not scr_b_rec_ok and any(
            "baseline play_script_sha256 mismatch" in m for m in scr_b_rec_failures
        )

        # 6. Baseline measurement-config mismatch (MSAA / scale / aspect / texture pack) (R2-3).
        for cfg_name, scene_patch, report_patch, expected_cfg_msg in (
            ("msaa", {"msaa": "off"}, {"msaa": "off"}, "baseline config mismatch on msaa"),
            ("scale", {"scale": 2}, {"scale": 2}, "baseline config mismatch on scale"),
            (
                "widescreen",
                {"widescreen": "classic"},
                {"widescreen": "classic"},
                "baseline config mismatch on widescreen",
            ),
            (
                "texture_pack",
                {"expected_texture_pack_active": True},
                {"texture_pack_active": True, "texture_pack_overrides": 12},
                "baseline config mismatch on texture_pack_active",
            ),
        ):
            cfg_scenes = [dataclasses.replace(scenes[0], **scene_patch)]
            cfg_report = make_report(**report_patch)
            mock_payload_file.write_text(json.dumps(cfg_report), encoding="utf-8")
            cfg_ok, cfg_summary = run_suite(
                app_cmd,
                cfg_scenes,
                thresholds,
                baseline_data=baseline,
                require_clean=True,
                expected_engine_sha=expected_sha,
                host_sampler=quiet_sampler,
            )
            assert not cfg_ok and any(expected_cfg_msg in m for m in cfg_summary["failures"]), (
                f"config mismatch {cfg_name} failed to trigger in run_suite: {cfg_summary['failures']}"
            )
            cfg_receipt = json.loads(json.dumps(clean_receipt))
            cfg_receipt["scenes"][0]["report"] = cfg_report
            cfg_rec_ok, cfg_rec_failures = verify_receipt(
                cfg_receipt,
                cfg_scenes,
                thresholds,
                baseline_data=baseline,
                expected_engine_sha=expected_sha,
                require_clean=True,
            )
            assert not cfg_rec_ok and any(expected_cfg_msg in m for m in cfg_rec_failures), (
                f"config mismatch {cfg_name} failed to trigger in verify_receipt: {cfg_rec_failures}"
            )

        # 7. Duplicate receipt scene ID hiding an earlier wrong-revision report (R2-4).
        dup_receipt = json.loads(json.dumps(clean_receipt))
        bad_entry = json.loads(json.dumps(clean_receipt["scenes"][0]))
        bad_entry["report"]["engine_sha"] = "f" * 40
        dup_receipt["scenes"] = [bad_entry, json.loads(json.dumps(clean_receipt["scenes"][0]))]
        dup_ok, dup_failures = verify_receipt(
            dup_receipt,
            scenes,
            thresholds,
            baseline_data=baseline,
            expected_engine_sha=expected_sha,
            require_clean=True,
        )
        assert not dup_ok, "duplicate scene entry in receipt unexpectedly passed!"
        assert any("duplicate scene entry in receipt" in m for m in dup_failures), dup_failures
        assert any("engine_sha mismatch" in m for m in dup_failures), dup_failures
        dup_receipt_path = root / "dup.receipt.json"
        dup_receipt_path.write_text(json.dumps(dup_receipt), encoding="utf-8")
        assert (
            main(
                [
                    "--verify-receipt",
                    str(dup_receipt_path),
                    "--scenes",
                    str(scenes_path),
                    "--baseline",
                    str(baseline_path),
                    "--expected-engine-sha",
                    expected_sha,
                ]
            )
            == 1
        ), "CLI --verify-receipt unexpectedly accepted duplicate receipt entries!"
        print("[self-test] PASS (caught R2-1/R2-3/R2-4 dual-path window, baseline ROM/script/config, and duplicate receipt bypasses)")

        # Exercise the same report bytes as live app output and a single-scene receipt.
        strict_cases: list[tuple[str, str, dict[str, Any], str]] = []
        entry = extract_baseline_entry(clean)
        clean_raw = json.dumps(clean)
        for key in ("platform", "gpu_backend"):
            missing = entry.copy()
            del missing[key]
            for label, bad_entry in (
                ("missing", missing),
                ("null", {**entry, key: None}),
                ("empty", {**entry, key: ""}),
            ):
                strict_cases.append(
                    (f"{label} {key}", clean_raw, bad_entry, f"baseline missing valid {key}")
                )
            changed = {**entry, key: entry[key].upper()}
            strict_cases.append(
                (f"case-only {key}", clean_raw, changed, f"baseline {key} mismatch")
            )

        active = make_report(texture_pack_active=True, texture_pack_overrides=1)
        for report, key, substitute in (
            (active, "texture_pack_active", 1),
            (active, "texture_pack_overrides", True),
            (clean, "texture_pack_active", 0),
            (clean, "texture_pack_overrides", False),
            (clean, "scale", 4.0),
        ):
            bad_entry = {**extract_baseline_entry(report), key: substitute}
            strict_cases.append(
                (
                    f"{key}={substitute!r}",
                    json.dumps(report),
                    bad_entry,
                    f"baseline config mismatch on {key}",
                )
            )

        # Keep the valid value last so a last-key-wins parser would accept the report.
        for key, duplicate in (
            ("engine_sha", clean_raw.replace("{", '{"engine_sha": null, ', 1)),
            ("pin_hashes.60", clean_raw.replace('"pin_hashes": {', '"pin_hashes": {"60": null, ', 1)),
        ):
            strict_cases.append((f"duplicate {key}", duplicate, entry, "duplicate JSON object key"))

        strict_baseline = root / "strict-baseline.json"
        for name, raw, bad_entry, expected in strict_cases:
            candidate = {**baseline, "scenes": {scenes[0].scene_id: bad_entry}}
            strict_baseline.write_text(json.dumps(candidate), encoding="utf-8")
            mock_payload_file.write_text(raw, encoding="utf-8")
            ok, summary = run_suite(
                app_cmd,
                scenes,
                thresholds,
                baseline_data=candidate,
                require_clean=True,
                expected_engine_sha=expected_sha,
                host_sampler=quiet_sampler,
            )
            assert not ok and any(expected in msg for msg in summary["failures"]), (
                f"{name} --require-clean: expected {expected!r}, got {summary['failures']}"
            )
            with contextlib.redirect_stderr(io.StringIO()) as errors:
                status = main(
                    [
                        "--verify-receipt", str(mock_payload_file),
                        "--scenes", str(scenes_path),
                        "--baseline", str(strict_baseline),
                        "--expected-engine-sha", expected_sha,
                    ]
                )
            assert status == 1 and expected in errors.getvalue(), (
                f"{name} --verify-receipt: expected {expected!r}, got {errors.getvalue()!r}"
            )
            print(f"[self-test] PASS (caught {name} on --require-clean and --verify-receipt)")

        total_cases = len(strict_cases)
        for name, raw_text, sampler, expected_substring in planted_raw_cases:
            total_cases += 1
            mock_payload_file.write_text(raw_text, encoding="utf-8")
            ok, summary = run_suite(
                app_cmd,
                scenes,
                thresholds,
                baseline_data=baseline,
                require_clean=True,
                expected_engine_sha=expected_sha,
                host_sampler=sampler,
            )
            assert not ok, f"self-test case {name} unexpectedly passed!"
            joined = " ; ".join(summary["failures"])
            assert expected_substring in joined, (
                f"self-test case {name} failed with wrong reason: expected {expected_substring!r} in {joined!r}"
            )
            print(f"[self-test] PASS (caught {name}): {summary['failures'][0]}")

        for name, payload, sampler, expected_substring in planted_cases:
            total_cases += 1
            mock_payload_file.write_text(json.dumps(payload), encoding="utf-8")
            ok, summary = run_suite(
                app_cmd,
                scenes,
                thresholds,
                baseline_data=baseline,
                require_clean=True,
                expected_engine_sha=expected_sha,
                host_sampler=sampler,
            )
            assert not ok, f"self-test case {name} unexpectedly passed!"
            joined = " ; ".join(summary["failures"])
            assert expected_substring in joined, (
                f"self-test case {name} failed with wrong reason: expected {expected_substring!r} in {joined!r}"
            )
            print(f"[self-test] PASS (caught {name}): {summary['failures'][0]}")

        # 3. Truthful launch scoreboard matrix (FN64-623):
        #    All 6 synthetic variants + 50 Hz PAL + bursty-gap + absolute <=16.67ms verdict + CPU lane identity.
        scoreboard_cases: list[tuple[str, dict[str, Any], bool, tuple[str, ...]]] = [
            (
                "scoreboard_300_field_control",
                make_report(),
                True,
                (),
            ),
            (
                "scoreboard_slow_wall_29_9_fps",
                make_report(
                    wall_ms={"p50": 33.4, "p95": 34.5, "max": 36.0, "worst_second_fps": 29.9}
                ),
                False,
                ("below 60Hz regional target", "wall_ms.worst_second_fps regressed"),
            ),
            (
                "scoreboard_sparse_75_of_300_submits",
                make_report(
                    submitted_presents=75,
                    unique_presents=75,
                    hd_fields=73,
                    ws_fields=73,
                ),
                False,
                ("submission_coverage below floor", "submission_coverage dropped", "hd_share dropped", "ws_share dropped"),
            ),
            (
                "scoreboard_combined_slow_and_sparse",
                make_report(
                    submitted_presents=75,
                    unique_presents=75,
                    hd_fields=73,
                    ws_fields=73,
                    wall_ms={"p50": 33.4, "p95": 34.5, "max": 36.0, "worst_second_fps": 29.9},
                ),
                False,
                (
                    "submission_coverage below floor",
                    "below 60Hz regional target",
                    "hd_share dropped",
                    "ws_share dropped",
                ),
            ),
            (
                "scoreboard_zero_submits",
                make_report(
                    submitted_presents=0,
                    unique_presents=0,
                    hd_fields=0,
                    ws_fields=0,
                ),
                False,
                ("submitted_presents=0",),
            ),
            (
                "scoreboard_2x_emu",
                make_report(
                    emulation_ms={"p50": 8.0, "p95": 11.0, "max": 14.0, "mean": 8.4},
                    emulation_cpu_ms={"p50": 7.0, "p95": 9.6, "max": 12.0, "mean": 7.2},
                ),
                False,
                ("emulation_ms.p50 regressed", "emulation_ms.p95 regressed", "emulation_cpu_ms.p50 regressed"),
            ),
            (
                "scoreboard_bursty_cadence_gap",
                make_report(
                    wall_ms={"p50": 16.67, "p95": 17.4, "max": 120.0, "worst_second_fps": 48.0}
                ),
                False,
                ("below 60Hz regional target", "wall_ms.worst_second_fps regressed"),
            ),
            (
                "scoreboard_bursty_present_drop",
                make_report(
                    submitted_presents=260,
                    unique_presents=180,
                    hd_fields=254,
                    ws_fields=254,
                ),
                False,
                ("submission_coverage below floor", "hd_share dropped", "ws_share dropped"),
            ),
            (
                "scoreboard_absolute_16_67ms_budget_breach",
                make_report(
                    emulation_ms={"p50": 15.2, "p95": 17.4, "max": 19.0, "mean": 15.8},
                    emulation_cpu_ms={"p50": 14.0, "p95": 16.9, "max": 18.2, "mean": 14.6},
                ),
                False,
                ("exceeded 60Hz field budget", "16.67ms"),
            ),
        ]
        for name, payload, expect_pass, expected_substrings in scoreboard_cases:
            total_cases += 1
            mock_payload_file.write_text(json.dumps(payload), encoding="utf-8")
            ok, summary = run_suite(
                app_cmd,
                scenes,
                thresholds,
                baseline_data=baseline,
                require_clean=True,
                expected_engine_sha=expected_sha,
                host_sampler=quiet_sampler,
            )
            assert ok is expect_pass, (
                f"scoreboard case {name}: expected pass={expect_pass}, got ok={ok}, failures={summary['failures']}"
            )
            joined = " ; ".join(summary["failures"])
            for needle in expected_substrings:
                assert needle in joined, f"scoreboard case {name}: missing {needle!r} in {joined!r}"

            # Also verify absolute product verdict without baseline (must block writing broken baselines!).
            if name in (
                "scoreboard_slow_wall_29_9_fps",
                "scoreboard_sparse_75_of_300_submits",
                "scoreboard_combined_slow_and_sparse",
                "scoreboard_zero_submits",
                "scoreboard_bursty_cadence_gap",
                "scoreboard_absolute_16_67ms_budget_breach",
            ):
                abs_ok, abs_summary = run_suite(
                    app_cmd,
                    scenes,
                    thresholds,
                    baseline_data=None,
                    require_clean=True,
                    expected_engine_sha=expected_sha,
                    host_sampler=quiet_sampler,
                )
                assert not abs_ok, f"scoreboard case {name} must also fail without a baseline!"
                assert APM.compute_metrics(payload)["product_verdict"] == "fail"
            elif expect_pass:
                m = APM.compute_metrics(payload)
                assert m["product_verdict"] == "pass"
                assert m["emulation_within_16_67ms"] is True
                assert m["effective_cpu_lane"] == "dynamic"
                assert m["play_native_share"] == 0.0
                assert m["hd_per_field"] == 292 / 300
                assert m["hd_per_submission"] == 292 / 300
                assert m["submission_coverage"] == 1.0

        # 50 Hz PAL regional cadence check: 49.8 fps PASS, 45.0 fps FAIL.
        pal_scenes = [dataclasses.replace(scenes[0], target_hz=50)]
        pal_clean = make_report(
            wall_ms={"p50": 20.0, "p95": 20.4, "max": 22.0, "worst_second_fps": 49.8},
            emulation_ms={"p50": 4.2, "p95": 6.0, "max": 7.5, "mean": 4.5},
        )
        mock_payload_file.write_text(json.dumps(pal_clean), encoding="utf-8")
        pal_ok, pal_summary = run_suite(
            app_cmd,
            pal_scenes,
            thresholds,
            baseline_data=None,
            require_clean=True,
            expected_engine_sha=expected_sha,
            host_sampler=quiet_sampler,
        )
        assert pal_ok, f"50Hz PAL clean run should pass at 49.8 fps: {pal_summary['failures']}"
        pal_baseline = {
            "schema": BASELINE_SCHEMA_V1,
            "platform": "macos",
            "gpu_backend": "metal",
            "engine_sha": expected_sha,
            "scenes": {pal_scenes[0].scene_id: extract_baseline_entry(pal_clean, target_hz=50)},
        }
        pal_slow = make_report(
            wall_ms={"p50": 22.2, "p95": 23.0, "max": 25.0, "worst_second_fps": 45.0},
            emulation_ms={"p50": 4.2, "p95": 6.0, "max": 7.5, "mean": 4.5},
        )
        mock_payload_file.write_text(json.dumps(pal_slow), encoding="utf-8")
        pal_slow_ok, pal_slow_summary = run_suite(
            app_cmd,
            pal_scenes,
            thresholds,
            baseline_data=pal_baseline,
            require_clean=True,
            expected_engine_sha=expected_sha,
            host_sampler=quiet_sampler,
        )
        assert not pal_slow_ok and any("below 50Hz regional target" in f for f in pal_slow_summary["failures"]), (
            f"50Hz PAL slow run should fail regional target: {pal_slow_summary['failures']}"
        )

        # Effective CPU lane identity + Decision #30 opt-in --expected-engine-mode native enforcement:
        # dynamic never mislabeled as native; dynamic-primary passes with play_native_share == 0;
        # explicit native-expected runs strictly enforce native lane + native_share drops!
        dyn_metrics = APM.compute_metrics(clean)
        assert dyn_metrics["effective_cpu_lane"] == "dynamic" and dyn_metrics["cpu_lane_consistent"] is True
        dyn_nonzero_share = make_report(play_native_share=0.25)
        dyn_nz_metrics = APM.compute_metrics(dyn_nonzero_share)
        assert dyn_nz_metrics["effective_cpu_lane"] == "invalid"
        assert dyn_nz_metrics["cpu_lane_consistent"] is False
        assert dyn_nz_metrics["product_verdict"] == "fail"
        mislabeled = make_report(
            engine_mode="native",
            execution_lane="native-overlays",
            native_instructions=0,
            play_native_instructions=0,
            dynamic_instructions=950_000,
            play_native_share=0.0,
            non_idle_native_share=0.0,
            native_by_origin={},
        )
        mislabeled_metrics = APM.compute_metrics(mislabeled)
        assert mislabeled_metrics["effective_cpu_lane"] != "native"
        assert mislabeled_metrics["cpu_lane_consistent"] is False
        assert mislabeled_metrics["product_verdict"] == "fail"

        # Opt-in --expected-engine-mode native suite: clean passes (omits --no-native),
        # receipt verifies with --expected-engine-mode native, and dynamic/zero-native/share-drop ALL fail!
        mock_payload_file.write_text(json.dumps(native_clean), encoding="utf-8")
        nat_ok, nat_summary = run_suite(
            app_cmd,
            native_override_scenes,
            thresholds,
            baseline_data=native_baseline,
            require_clean=True,
            expected_engine_sha=expected_sha,
            host_sampler=quiet_sampler,
        )
        assert nat_ok, f"explicit native-expected run failed: {nat_summary['failures']}"
        nat_argv = json.loads(mock_argv_log.read_text(encoding="utf-8"))
        assert "--no-native" not in nat_argv
        assert APM.compute_metrics(native_clean)["effective_cpu_lane"] == "native"

        nat_receipt = {k: v for k, v in nat_summary.items() if k != "_raw_reports"}
        nat_receipt_path = root / "native.receipt.json"
        nat_receipt_path.write_text(json.dumps(nat_receipt), encoding="utf-8")
        assert (
            main(
                [
                    "--verify-receipt",
                    str(nat_receipt_path),
                    "--scenes",
                    str(scenes_path),
                    "--baseline",
                    str(native_baseline_path),
                    "--expected-engine-mode",
                    "native",
                    "--expected-engine-sha",
                    expected_sha,
                ]
            )
            == 0
        ), "CLI --verify-receipt --expected-engine-mode native failed on valid native receipt"
        # Verifying a native receipt without --expected-engine-mode (defaults to dynamic) MUST fail!
        with contextlib.redirect_stderr(io.StringIO()) as err_buf:
            rc_mode_mismatch = main(
                [
                    "--verify-receipt",
                    str(nat_receipt_path),
                    "--scenes",
                    str(scenes_path),
                    "--expected-engine-sha",
                    expected_sha,
                ]
            )
        assert rc_mode_mismatch == 1 and "engine_mode mismatch" in err_buf.getvalue()

        for nat_case, nat_payload, expected_sub in (
            ("native_rejects_dynamic", clean, "engine_mode mismatch"),
            ("native_rejects_zero_native", mislabeled, "native mode reported zero native instructions"),
            (
                "native_rejects_dynamic_lane",
                make_report(engine_mode="native", execution_lane="dynamic"),
                "inconsistent execution_lane 'dynamic'",
            ),
            (
                "native_rejects_play_native_share_drop",
                make_report(
                    engine_mode="native",
                    native_instructions=852_000,
                    dynamic_instructions=98_000,
                    play_native_instructions=700_000,
                    play_native_share=round(700_000 / 790_000, 6),
                    non_idle_native_share=round(852_000 / 950_000, 6),
                    native_by_origin={"proven_resident": 640_000, "proven_overlay": 212_000},
                ),
                "play_native_share dropped",
            ),
            (
                "native_rejects_non_idle_native_share_drop",
                make_report(
                    engine_mode="native",
                    native_instructions=836_000,
                    dynamic_instructions=114_000,
                    non_idle_native_share=round(836_000 / 950_000, 6),
                    native_by_origin={"proven_resident": 624_000, "proven_overlay": 212_000},
                ),
                "non_idle_native_share dropped",
            ),
        ):
            total_cases += 1
            mock_payload_file.write_text(json.dumps(nat_payload), encoding="utf-8")
            nok, nsum = run_suite(
                app_cmd,
                native_override_scenes,
                thresholds,
                baseline_data=native_baseline,
                require_clean=True,
                expected_engine_sha=expected_sha,
                host_sampler=quiet_sampler,
            )
            joined_n = " ; ".join(nsum["failures"])
            assert not nok and expected_sub in joined_n, (nat_case, joined_n)

        # Cross-mode baseline comparison (dynamic actual vs native baseline) MUST fail loudly!
        cross_errs = compare_against_baseline(clean, native_baseline["scenes"]["synthetic_hd_ws"], thresholds)
        assert any("baseline config mismatch on engine_mode" in e for e in cross_errs), cross_errs
        assert any("effective_cpu_lane changed" in e for e in cross_errs), cross_errs

        # R2-B1: Exact unrounded boundary tests (59.496 fps, 49.496 fps, 16.6704 ms MUST FAIL).
        for label, scene_list, rep_patch, needle in (
            (
                "unrounded_59_496_fps_60hz",
                scenes,
                {"wall_ms": {"p50": 16.67, "p95": 17.0, "max": 18.0, "worst_second_fps": 59.496}},
                "below 60Hz regional target",
            ),
            (
                "unrounded_49_496_fps_50hz",
                pal_scenes,
                {"wall_ms": {"p50": 20.0, "p95": 20.4, "max": 22.0, "worst_second_fps": 49.496}},
                "below 50Hz regional target",
            ),
            (
                "unrounded_16_6704_ms_60hz",
                scenes,
                {"emulation_ms": {"p50": 10.0, "p95": 16.6704, "max": 18.0, "mean": 11.0}},
                "exceeded 60Hz field budget",
            ),
        ):
            r_edge = make_report(**rep_patch)
            m_edge = APM.compute_metrics(r_edge, target_hz=scene_list[0].target_hz)
            assert m_edge["product_verdict"] == "fail", f"{label}: expected fail verdict, got {m_edge}"
            if label == "unrounded_16_6704_ms_60hz":
                assert m_edge["emulation_within_field_budget"] is False
            mock_payload_file.write_text(json.dumps(r_edge), encoding="utf-8")
            ok_edge, sum_edge = run_suite(
                app_cmd, scene_list, thresholds, baseline_data=None,
                require_clean=True, expected_engine_sha=expected_sha, host_sampler=quiet_sampler,
            )
            assert not ok_edge and any(needle in f for f in sum_edge["failures"]), (label, sum_edge["failures"])

        # R2-B2: Weakening scene threshold overrides MUST NOT disable unconditional product floors;
        # tightening overrides MUST still take effect.
        weak_scene = [
            dataclasses.replace(
                scenes[0],
                thresholds={
                    "min_worst_second_fps": 25.0,
                    "max_emulation_p95_ms": 30.0,
                    "min_submission_coverage": 0.1,
                    "max_audio_active_underrun_abs": 5,
                },
            )
        ]
        bad_prod_rep = make_report(
            wall_ms={"p50": 33.4, "p95": 34.5, "max": 36.0, "worst_second_fps": 29.9},
            emulation_ms={"p50": 18.0, "p95": 22.0, "max": 24.0, "mean": 19.0},
            submitted_presents=75,
            unique_presents=75,
            hd_fields=73,
            ws_fields=73,
            audio_underrun_slots=1,
            audio_active_underrun_slots=1,
        )
        mock_payload_file.write_text(json.dumps(bad_prod_rep), encoding="utf-8")
        ok_weak, sum_weak = run_suite(
            app_cmd, weak_scene, thresholds, baseline_data=None,
            require_clean=True, expected_engine_sha=expected_sha, host_sampler=quiet_sampler,
        )
        joined_weak = " ; ".join(sum_weak["failures"])
        assert not ok_weak
        assert "below 60Hz regional target" in joined_weak
        assert "exceeded 60Hz field budget" in joined_weak
        assert "submission_coverage below floor" in joined_weak
        assert "exceeded absolute ceiling 0" in joined_weak

        tight_scene = [dataclasses.replace(scenes[0], thresholds={"max_emulation_p95_ms": 5.0})]
        mock_payload_file.write_text(json.dumps(make_report()), encoding="utf-8")  # emu p95 = 5.5ms
        ok_tight, sum_tight = run_suite(
            app_cmd, tight_scene, thresholds, baseline_data=None,
            require_clean=True, expected_engine_sha=expected_sha, host_sampler=quiet_sampler,
        )
        assert not ok_tight and any("exceeded 60Hz field budget" in f for f in sum_tight["failures"])

        # R2-B3: PAL identity preserved across flagship load (base+pack), write_baseline_file, CLI output, and region binding.
        pal_flagship_path = root / "flagship-pal.json"
        pal_flagship_path.write_text(
            json.dumps({
                "schema": FLAGSHIP_PANEL_SCHEMA_V1,
                "scenes": {
                    rom_sha: {
                        "rom": "synthetic.z64",
                        "script": "synthetic.play.json",
                        "pins": [60, 180, 300],
                        "pack": "pack_dir",
                        "target_hz": 50,
                    }
                },
            }),
            encoding="utf-8",
        )
        pal_fl_scenes = load_scenes(pal_flagship_path)
        assert pal_fl_scenes[0].target_hz == 50 and pal_fl_scenes[1].target_hz == 50
        pal_19ms = make_report(
            wall_ms={"p50": 20.0, "p95": 20.4, "max": 22.0, "worst_second_fps": 49.8},
            emulation_ms={"p50": 15.0, "p95": 19.0, "max": 19.5, "mean": 16.0},
            emulation_cpu_ms={"p50": 14.0, "p95": 18.0, "max": 19.0, "mean": 15.0},
        )
        mock_payload_file.write_text(json.dumps(pal_19ms), encoding="utf-8")
        ok_p19, sum_p19 = run_suite(
            app_cmd, pal_scenes, thresholds, baseline_data=None,
            require_clean=True, expected_engine_sha=expected_sha, host_sampler=quiet_sampler,
        )
        assert ok_p19, f"49.8fps/19ms PAL run must pass: {sum_p19['failures']}"
        assert sum_p19["scenes"][0]["metrics"]["target_hz"] == 50
        assert sum_p19["scenes"][0]["metrics"]["product_verdict"] == "pass"
        pal_base_file = root / "pal-baseline.json"
        write_baseline_file(pal_base_file, sum_p19["_raw_reports"], scenes=pal_scenes, thresholds=thresholds)
        pal_base_loaded = load_baseline(pal_base_file)
        assert pal_base_loaded["scenes"][pal_scenes[0].scene_id]["target_hz"] == 50
        assert pal_base_loaded["scenes"][pal_scenes[0].scene_id]["product_verdict"] == "pass"
        # Comparing a 60Hz scene against a 50Hz baseline MUST fail with target_hz mismatch.
        mock_payload_file.write_text(json.dumps(make_report()), encoding="utf-8")
        ok_hz_mis, sum_hz_mis = run_suite(
            app_cmd, scenes, thresholds, baseline_data=pal_base_loaded,
            require_clean=True, expected_engine_sha=expected_sha, host_sampler=quiet_sampler,
        )
        assert not ok_hz_mis and any("baseline target_hz mismatch" in f for f in sum_hz_mis["failures"])

        # R2-B4: Malformed baselines (missing worst_second_fps, bool native_instructions, NaN shares,
        # bool submitted_presents, wrong metrics_version) MUST fail closed.
        base_entry_clean = extract_baseline_entry(clean)
        for bad_name, bad_patch in (
            ("missing_worst_fps", {"wall_ms": {"p50": 16.67, "p95": 17.2, "max": 18.5}}),
            ("bool_native_ins", {"native_instructions": False, "play_native_instructions": 0}),
            ("nan_native_share", {"play_native_share": float("nan")}),
            ("bool_submitted", {"submitted_presents": True}),
            ("wrong_metrics_version", {"metrics_version": 99}),
        ):
            bad_b = {**base_entry_clean, **bad_patch}
            errs = compare_against_baseline(clean, bad_b, thresholds)
            assert errs, f"malformed baseline {bad_name} unexpectedly passed!"

        # R2-B5: Absolute active audio ceiling (0) MUST still fail even when baseline also had 1 underrun.
        audio_base = {**base_entry_clean, "audio_active_underrun_slots": 1, "audio_underrun_slots": 1}
        audio_act = make_report(audio_active_underrun_slots=1, audio_underrun_slots=1)
        audio_errs = compare_against_baseline(audio_act, audio_base, thresholds)
        assert any("exceeded absolute ceiling" in e for e in audio_errs), audio_errs

        # R3-New: CLI main() printing a rejected report (bool native_instructions OR missing gpu_backend)
        # MUST NOT raise ValueError/KeyError; it must exit 1 and print the validation failure cleanly.
        for cli_lbl, cli_rep, expected_err_needle in (
            ("bool_native_instructions", make_report(native_instructions=False), "non-integer or negative counter"),
            (
                "missing_gpu_backend",
                {k: v for k, v in make_report().items() if k != "gpu_backend"},
                "report missing required keys: gpu_backend",
            ),
        ):
            bad_cli_bin = root / f"mock_bad_cli_{cli_lbl}.py"
            bad_cli_bin.write_text(
                f"#!{sys.executable}\n"
                "import json, sys\n"
                "from pathlib import Path\n"
                "args = sys.argv[1:]\n"
                "rep = Path(args[args.index('--play-report') + 1])\n"
                "rep.parent.mkdir(parents=True, exist_ok=True)\n"
                f"rep.write_text({json.dumps(json.dumps(cli_rep))}, encoding='utf-8')\n",
                encoding="utf-8",
            )
            bad_cli_bin.chmod(0o700)
            with contextlib.redirect_stdout(io.StringIO()) as cli_out, contextlib.redirect_stderr(io.StringIO()) as cli_err:
                cli_rc = main([
                    "--bin", str(bad_cli_bin),
                    "--scenes", str(scenes_path),
                    "--expected-engine-sha", expected_sha,
                    "--allow-busy-host",
                ])
            assert cli_rc == 1, f"{cli_lbl}: expected rc=1, got {cli_rc}"
            assert expected_err_needle in cli_err.getvalue(), (cli_lbl, cli_err.getvalue())

        print("[self-test] PASS (truthful scoreboard 6-variant matrix + 50Hz PAL + bursty-gap + <=16.67ms + CPU lane identity + R2-B1..B5 + R3)")

    print(
        f"[check-app-play] self-test passed (clean + idle-silence + flagship-panel + "
        f"safe-scene-id + receipt-verify + {total_cases} planted regressions/bypasses caught loudly)"
    )
    return 0


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run real release desktop app play-script scorecards and check against a baseline."
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in planted-regression, bypass, and disturbed-run self-tests and exit.",
    )
    parser.add_argument(
        "--verify-receipt",
        type=Path,
        default=None,
        help="Re-verify a saved summary or play-report JSON receipt against --scenes and revision/baseline gates.",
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
        help="Path to private scene list JSON (`fn64.app-play-scenes.v1` or `fn64.flagship.v1`).",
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
        "--expected-engine-mode",
        choices=VALID_ENGINE_MODES,
        default=None,
        help=(
            "Override expected engine_mode for all loaded scenes ('dynamic' or 'native'). "
            "Scenes omitting engine_mode default to 'dynamic' (Decision #30); pass "
            "'--expected-engine-mode native' for opt-in AOT diagnostics."
        ),
    )
    parser.add_argument(
        "--expected-engine-sha",
        type=str,
        default=None,
        help="Exact 40-char git SHA that reports must carry (defaults to HEAD when --require-clean or --verify-receipt is set).",
    )
    parser.add_argument(
        "--require-clean",
        action="store_true",
        help="Reject reports whose build reports dirty=true or unstamped engine_sha.",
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
        help="Maximum allowed emulation_ms and emulation_cpu_ms slowdown percentage over baseline (default: 5.0).",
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
    scenes = load_scenes(
        args.scenes,
        rom_dir=args.rom_dir,
        script_dir=args.script_dir,
        expected_engine_mode=args.expected_engine_mode,
    )
    baseline_data = load_baseline(args.baseline) if args.baseline is not None else None
    thresholds = Thresholds(
        max_emulation_slowdown_pct=args.max_slowdown_pct,
        max_emulation_cpu_slowdown_pct=args.max_slowdown_pct,
        max_hd_share_drop=args.max_hd_drop,
        max_ws_share_drop=args.max_ws_drop,
        max_native_share_drop=args.max_native_drop,
        max_non_idle_native_share_drop=args.max_native_drop,
        max_load_ratio=args.max_load_ratio,
    )

    expected_engine_sha = args.expected_engine_sha
    if expected_engine_sha is None and (args.require_clean or args.verify_receipt is not None):
        expected_engine_sha = resolve_git_head(repo_root)
        if expected_engine_sha is None:
            print(
                "error: cannot resolve git HEAD for revision binding; pass --expected-engine-sha <40-hex>",
                file=sys.stderr,
            )
            return 2

    if args.verify_receipt is not None:
        try:
            receipt_data = json.loads(
                args.verify_receipt.read_text(encoding="utf-8"),
                object_pairs_hook=_unique_object_pairs,
            )
        except Exception as exc:
            print(f"error: unreadable receipt {args.verify_receipt}: {exc}", file=sys.stderr)
            return 1
        ok, failures = verify_receipt(
            receipt_data,
            scenes,
            thresholds,
            baseline_data=baseline_data,
            expected_engine_sha=expected_engine_sha,
            require_clean=True,
            allow_no_audio=args.allow_no_audio,
        )
        if ok:
            print(
                f"[check-app-play] RECEIPT OK ({len(scenes)} scene(s), engine_sha={expected_engine_sha})"
            )
            return 0
        for msg in failures:
            print(f"  FAIL: {msg}", file=sys.stderr)
        return 1

    app_bin = (args.bin or default_app_binary(repo_root)).resolve()
    if not app_bin.is_file():
        print(
            f"error: app binary not found at {app_bin} (build with `cargo build --release -p fn64-shell`)",
            file=sys.stderr,
        )
        return 2

    ok, summary = run_suite(
        [str(app_bin)],
        scenes,
        thresholds,
        baseline_data=baseline_data,
        reports_dir=args.reports_dir,
        profile_dir=args.profile_dir,
        require_clean=args.require_clean,
        expected_engine_sha=expected_engine_sha,
        allow_busy_host=args.allow_busy_host,
        allow_no_audio=args.allow_no_audio,
        timeout_secs=args.timeout_secs,
    )

    raw_reports = summary.pop("_raw_reports", {})
    if args.summary_out is not None:
        args.summary_out.parent.mkdir(parents=True, exist_ok=True)
        args.summary_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    scenes_by_id = {s.scene_id: s for s in scenes}
    for entry in summary["scenes"]:
        rep = entry.get("report")
        if rep:
            scene = scenes_by_id.get(entry["id"])
            scene_hz = scene.target_hz if scene is not None else None
            scene_thr = thresholds.with_overrides(scene.thresholds) if scene is not None else thresholds
            metrics = entry.get("metrics")
            if metrics is None:
                try:
                    metrics = APM.compute_metrics(
                        rep, target_hz=scene_hz, thresholds=scene_thr.to_metric_thresholds()
                    )
                except (ValueError, KeyError, TypeError):
                    metrics = None
            if metrics is not None:
                try:
                    emu = rep.get("emulation_ms") if isinstance(rep.get("emulation_ms"), Mapping) else {}
                    cpu = rep.get("emulation_cpu_ms") if isinstance(rep.get("emulation_cpu_ms"), Mapping) else {}
                    wall = rep.get("wall_ms") if isinstance(rep.get("wall_ms"), Mapping) else {}
                    print(
                        f"[{entry['status'].upper()}] {entry['id']}: "
                        f"lane={metrics['effective_cpu_lane']} ({rep.get('execution_lane', 'unknown')}) "
                        f"backend={rep.get('gpu_backend', 'unknown')} "
                        f"emu_p50={float(emu.get('p50', 0.0)):.2f}ms cpu_p50={float(cpu.get('p50', 0.0)):.2f}ms "
                        f"emu_p95={float(emu.get('p95', 0.0)):.2f}ms (<= {metrics['field_budget_ms']:.2f}ms: {metrics['product_verdict']}) "
                        f"worst_fps={float(wall.get('worst_second_fps', 0.0)):.2f}/{metrics['target_hz']}Hz "
                        f"submits={rep.get('submitted_presents', 0)}/{rep.get('fields_run', 0)} ({metrics['submission_coverage_pct']:.1f}%) "
                        f"native={float(rep.get('play_native_share', 0.0)):.3f}/{float(rep.get('non_idle_native_share', 0.0)):.3f} "
                        f"hd={metrics['hd_per_field_pct']:.1f}%/field ({metrics['hd_per_submission_pct']:.1f}%/sub) "
                        f"ws={metrics['ws_per_field_pct']:.1f}%/field ({metrics['ws_per_submission_pct']:.1f}%/sub) "
                        f"audio_active_underrun={rep.get('audio_active_underrun_slots', 0)} "
                        f"visible={rep.get('window_visible_all_seconds', False)}"
                    )
                except (KeyError, TypeError, ValueError):
                    print(f"[{entry['status'].upper()}] {entry['id']}: invalid report fields")
            else:
                print(f"[{entry['status'].upper()}] {entry['id']}: invalid report metrics")
        else:
            print(f"[{entry['status'].upper()}] {entry['id']}: no valid report")
        for msg in entry.get("failures", []):
            print(f"  FAIL: {msg}", file=sys.stderr)

    if ok and args.write_baseline is not None:
        write_baseline_file(
            args.write_baseline,
            raw_reports,
            scenes=scenes,
            thresholds=thresholds,
        )
        print(f"[check-app-play] wrote baseline to {args.write_baseline}")

    if not ok:
        print(
            f"[check-app-play] FAILED ({len(summary['failures'])} issue(s))",
            file=sys.stderr,
        )
        return 1
    print(f"[check-app-play] PASS ({len(scenes)} scene(s))")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
