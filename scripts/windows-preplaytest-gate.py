#!/usr/bin/env python3
"""Automated Windows Pre-Playtest Gate for fn64.

Repeatable verification gate runnable directly on Windows 11 PowerShell or
orchestrated over SSH. Verifies:
  1. PE Icon Resource Audit (`pe_icon`) via package-windows.py::check_pe_icon_resource
     plus strict 7-canonical-frame RT_GROUP_ICON / RT_ICON (1..7) verification.
  2. Doctor & Engine Revision Match (`doctor`) via `fn64.exe --json doctor`.
  3. Cold Native AOT Compile Gate (`native_compile`) via `fn64.exe --json recompile`.
  4. Live-GPU Native AOT Run & fn64.log Health Gate (`live_boot`), including
     Native AOT lane proof, zero [ERROR]/panic lines, p95 frame time and audio
     underrun gates, and optional curated title verification.

Pure Python 3 stdlib only; no shell globbing on ROM paths (safe for `[!]` names).
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
from enum import Enum
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable

SCHEMA_VERSION = "fn64.windows-preplaytest-gate.v1"
DEFAULT_EXPECTED_ICON_FRAMES = 7
DEFAULT_MIN_NATIVE_PCT = 75.0
DEFAULT_MAX_P95_MS = 16.67
DEFAULT_DURATION_S = 20.0
DEFAULT_HANDOFF_DURATION_S = 10.0
DEFAULT_CLOSE_GRACE_S = 8.0
DEFAULT_COMPILE_TIMEOUT_S = 600.0
DEFAULT_DOCTOR_TIMEOUT_S = 30.0
DEFAULT_BUILD_LOG_TAIL_LINES = 20
MAX_CAPTURED_STDIO_BYTES = 65_536
RELAUNCH_HANDOFF_GRACE_S = 3.0

RT_ICON = 3
RT_GROUP_ICON = 14
PE_RESOURCE_DIRECTORY_INDEX = 2
PE_RESOURCE_SUBDIR_BIT = 0x8000_0000
WM_CLOSE = 0x0010

SCRIPTS_DIR = Path(__file__).resolve().parent


class CheckStatus(str, Enum):
    PASS = "PASS"
    FAIL = "FAIL"
    SKIP = "SKIP"


@dataclass(frozen=True)
class CheckResult:
    check_id: str
    status: CheckStatus
    summary: str
    target: str | None = None
    elapsed_s: float = 0.0
    metrics: dict[str, Any] = field(default_factory=dict)
    details: list[str] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {
            "check_id": self.check_id,
            "target": self.target,
            "status": self.status.value,
            "summary": self.summary,
            "elapsed_s": round(self.elapsed_s, 3),
            "metrics": self.metrics,
            "details": list(self.details),
        }


@dataclass(frozen=True)
class GateReport:
    exe: str
    expected_rev: str | None
    checks: list[CheckResult]
    elapsed_s: float
    schema: str = SCHEMA_VERSION

    @property
    def overall(self) -> CheckStatus:
        if any(check.status == CheckStatus.FAIL for check in self.checks):
            return CheckStatus.FAIL
        return CheckStatus.PASS

    @property
    def counts(self) -> dict[str, int]:
        passed = sum(1 for c in self.checks if c.status == CheckStatus.PASS)
        failed = sum(1 for c in self.checks if c.status == CheckStatus.FAIL)
        skipped = sum(1 for c in self.checks if c.status == CheckStatus.SKIP)
        return {
            "pass": passed,
            "fail": failed,
            "skip": skipped,
            "total": len(self.checks),
        }

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema": self.schema,
            "overall": self.overall.value,
            "exe": self.exe,
            "expected_rev": self.expected_rev,
            "elapsed_s": round(self.elapsed_s, 3),
            "counts": self.counts,
            "checks": [check.to_dict() for check in self.checks],
        }


@dataclass(frozen=True)
class CommandResult:
    returncode: int
    stdout: str
    stderr: str
    elapsed_s: float
    timed_out: bool = False


@dataclass(frozen=True)
class LiveSessionOutcome:
    returncode: int | None
    stdout: str
    stderr: str
    elapsed_s: float
    observed_window_titles: list[str]
    forced_terminate: bool = False
    early_exit: bool = False
    close_messages_sent: int = 0


@dataclass(frozen=True)
class LogSnapshot:
    primary_path: Path
    primary_offset: int
    rotated_path: Path
    rotated_size: int
    fallback_path: Path | None = None
    fallback_offset: int = 0


@dataclass(frozen=True)
class PeIconFrame:
    width: int
    height: int
    bytes_in_res: int
    resource_id: int

    @property
    def dimension_label(self) -> str:
        w = 256 if self.width == 0 else self.width
        h = 256 if self.height == 0 else self.height
        return f"{w}x{h}"


@dataclass(frozen=True)
class RecompileParsed:
    status: str | None
    native_percent: float | None
    functions: int | None
    output_path: str | None
    sha256: str | None
    failed_count: int
    error: str | None


@dataclass(frozen=True)
class LiveLogAnalysis:
    line_count: int
    rom_launch_seen: bool
    session_exit_seen: bool
    native_lane_confirmed: bool
    detected_lanes: list[str]
    detected_modes: list[str]
    error_lines: list[str]
    panic_lines: list[str]
    p95_ms: float | None
    p99_ms: float | None
    avg_ms: float | None
    max_ms: float | None
    fps: float | None
    fields: int | None
    over_budget: int | None
    underruns: int | None
    renderer: str | None
    adapter: str | None
    backend: str | None
    logged_titles: list[str]


CommandRunner = Callable[[list[str], float], CommandResult]
LiveSessionRunner = Callable[
    [list[str], float, float, Path | None],
    LiveSessionOutcome,
]


def default_exe_path(
    env: dict[str, str] | None = None,
    *,
    platform: str | None = None,
    home: Path | None = None,
) -> Path:
    effective_env = env if env is not None else dict(os.environ)
    plat = platform or sys.platform
    user_home = home or Path.home()
    if plat.startswith("win"):
        profile = effective_env.get("USERPROFILE")
        base = Path(profile) if profile else user_home
        return base / "fn64" / "fn64.exe"
    return user_home / ".local" / "bin" / "fn64"


def default_data_dir(
    env: dict[str, str] | None = None,
    *,
    platform: str | None = None,
    home: Path | None = None,
) -> Path:
    effective_env = env if env is not None else dict(os.environ)
    override = effective_env.get("FN64_DATA_DIR")
    if override:
        return Path(override)
    plat = platform or sys.platform
    user_home = home or Path.home()
    if plat.startswith("win"):
        appdata = effective_env.get("APPDATA")
        if appdata:
            return Path(appdata) / "fn64"
        return user_home / "AppData" / "Roaming" / "fn64"
    if plat == "darwin":
        return user_home / "Library" / "Application Support" / "fn64"
    xdg = effective_env.get("XDG_DATA_HOME")
    if xdg:
        return Path(xdg) / "fn64"
    return user_home / ".local" / "share" / "fn64"


def resolve_log_paths(
    *,
    log_path: Path | None = None,
    profile_dir: Path | None = None,
    data_dir: Path | None = None,
    env: dict[str, str] | None = None,
    platform: str | None = None,
    home: Path | None = None,
) -> tuple[Path, Path | None]:
    """Return (primary_fn64_log, optional_legacy_logs_subdir_fallback).

    Matches crates/fn64-shell/src/runtime_log.rs:48:
      - Under --profile-dir <DIR>: <DIR>/fn64.log
      - Otherwise: <data_dir>/fn64.log
    Also checks <root>/logs/fn64.log as a secondary fallback if primary has no new lines.
    """
    if log_path is not None:
        return log_path, None
    root = profile_dir if profile_dir is not None else (
        data_dir if data_dir is not None else default_data_dir(env, platform=platform, home=home)
    )
    return root / "fn64.log", root / "logs" / "fn64.log"


_PACKAGE_WINDOWS_MODULE: Any = None


def load_package_windows() -> Any:
    """Import scripts/package-windows.py cleanly via importlib."""
    global _PACKAGE_WINDOWS_MODULE
    if _PACKAGE_WINDOWS_MODULE is not None:
        return _PACKAGE_WINDOWS_MODULE
    script_path = SCRIPTS_DIR / "package-windows.py"
    spec = importlib.util.spec_from_file_location("fn64_package_windows", script_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {script_path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    _PACKAGE_WINDOWS_MODULE = module
    return module


def _pe_header_offset(blob: bytes) -> int:
    if len(blob) < 64 or blob[:2] != b"MZ":
        raise ValueError("missing DOS header (MZ)")
    pe = struct.unpack_from("<I", blob, 60)[0]
    optional = pe + 24
    if optional + 70 > len(blob):
        raise ValueError("truncated PE headers")
    if blob[pe:pe + 6] != b"PE\0\0\x64\x86" or blob[optional:optional + 2] != b"\x0b\x02":
        raise ValueError("expected a Windows x64 PE32+ executable")
    return pe


def inspect_pe_icon_frames(blob: bytes, pe: int) -> tuple[list[PeIconFrame], dict[int, int]]:
    """Parse RT_GROUP_ICON frames and RT_ICON resource ID -> byte size map from PE .rsrc."""
    optional = pe + 24
    size = struct.unpack_from("<H", blob, pe + 20)[0]
    count = struct.unpack_from("<H", blob, pe + 6)[0]
    sections = optional + size
    if size < 112 or sections + count * 40 > len(blob):
        raise ValueError("invalid PE headers")
    directories = struct.unpack_from("<I", blob, optional + 108)[0]
    if directories <= PE_RESOURCE_DIRECTORY_INDEX or directories > (size - 112) // 8:
        raise ValueError("missing PE resource table (.rsrc)")
    rsrc_rva, rsrc_size = struct.unpack_from(
        "<II", blob, optional + 112 + 8 * PE_RESOURCE_DIRECTORY_INDEX,
    )
    if not rsrc_rva or not rsrc_size:
        raise ValueError("missing PE resource table (.rsrc)")

    def section_region(rva: int) -> memoryview:
        for section in range(sections, sections + count * 40, 40):
            start, length, raw = struct.unpack_from("<III", blob, section + 12)
            if start <= rva < start + length and raw + length <= len(blob):
                return memoryview(blob)[raw + rva - start:raw + length]
        raise ValueError("unmapped PE section address")

    rsrc = None
    for section in range(sections, sections + count * 40, 40):
        name = blob[section:section + 8].rstrip(b"\0")
        start, length, raw = struct.unpack_from("<III", blob, section + 12)
        if name == b".rsrc" and start <= rsrc_rva < start + length:
            offset = raw + rsrc_rva - start
            avail = length - (rsrc_rva - start)
            if raw + length > len(blob) or rsrc_size > avail:
                raise ValueError("truncated PE .rsrc section")
            rsrc = memoryview(blob)[offset:offset + rsrc_size]
            break
    if rsrc is None:
        raise ValueError("missing PE .rsrc section")

    def read_dir(offset: int) -> tuple[list[tuple[int, int]], list[tuple[int, int]]]:
        if offset + 16 > len(rsrc):
            raise ValueError("truncated PE resource directory")
        named_count, id_count = struct.unpack_from("<HH", rsrc, offset + 12)
        pos = offset + 16
        end = pos + (named_count + id_count) * 8
        if end > len(rsrc):
            raise ValueError("truncated PE resource directory entries")
        named = [struct.unpack_from("<II", rsrc, pos + 8 * i) for i in range(named_count)]
        ids = [
            struct.unpack_from("<II", rsrc, pos + 8 * (named_count + i))
            for i in range(id_count)
        ]
        return named, ids

    def read_leaf_data(lang_dir_offset: int) -> memoryview:
        named_langs, id_langs = read_dir(lang_dir_offset)
        entries = named_langs + id_langs
        if not entries:
            raise ValueError("empty PE resource language directory")
        _, data_entry_off = entries[0]
        if data_entry_off & PE_RESOURCE_SUBDIR_BIT:
            raise ValueError("unexpected nested PE resource language directory")
        if data_entry_off + 16 > len(rsrc):
            raise ValueError("truncated PE resource data entry")
        data_rva, data_size = struct.unpack_from("<II", rsrc, data_entry_off)
        if data_size == 0:
            raise ValueError("empty PE icon resource payload")
        region = section_region(data_rva)
        if data_size > len(region):
            raise ValueError("truncated PE icon resource payload")
        return region[:data_size]

    _, root_ids = read_dir(0)
    root_map = {res_id: off for res_id, off in root_ids}
    group_off = root_map.get(RT_GROUP_ICON)
    icon_off = root_map.get(RT_ICON)
    if group_off is None or not (group_off & PE_RESOURCE_SUBDIR_BIT):
        raise ValueError("missing PE RT_GROUP_ICON resource in .rsrc")
    if icon_off is None or not (icon_off & PE_RESOURCE_SUBDIR_BIT):
        raise ValueError("missing PE RT_ICON resources in .rsrc")

    _, icon_id_entries = read_dir(icon_off & ~PE_RESOURCE_SUBDIR_BIT)
    rt_icon_sizes: dict[int, int] = {}
    for icon_id, lang_off in icon_id_entries:
        if not (lang_off & PE_RESOURCE_SUBDIR_BIT):
            raise ValueError("malformed PE RT_ICON directory")
        rt_icon_sizes[icon_id] = len(read_leaf_data(lang_off & ~PE_RESOURCE_SUBDIR_BIT))

    named_groups, id_groups = read_dir(group_off & ~PE_RESOURCE_SUBDIR_BIT)
    group_entries = named_groups + id_groups
    if not group_entries:
        raise ValueError("empty PE RT_GROUP_ICON directory")
    _, group_lang_off = group_entries[0]
    if not (group_lang_off & PE_RESOURCE_SUBDIR_BIT):
        raise ValueError("malformed PE RT_GROUP_ICON directory")
    group_data = read_leaf_data(group_lang_off & ~PE_RESOURCE_SUBDIR_BIT)
    if len(group_data) < 6:
        raise ValueError("truncated PE RT_GROUP_ICON payload")
    reserved, icon_type, frame_count = struct.unpack_from("<HHH", group_data, 0)
    if reserved != 0 or icon_type != 1 or frame_count == 0:
        raise ValueError("invalid PE RT_GROUP_ICON header")
    if len(group_data) < 6 + 14 * frame_count:
        raise ValueError("truncated PE RT_GROUP_ICON entries")

    frames: list[PeIconFrame] = []
    for idx in range(frame_count):
        width, height = struct.unpack_from("<BB", group_data, 6 + 14 * idx)
        bytes_in_res, n_id = struct.unpack_from("<IH", group_data, 6 + 14 * idx + 8)
        frames.append(
            PeIconFrame(
                width=width,
                height=height,
                bytes_in_res=bytes_in_res,
                resource_id=n_id,
            )
        )
    return frames, rt_icon_sizes


def audit_pe_icon(
    exe_path: Path,
    *,
    expected_frames: int = DEFAULT_EXPECTED_ICON_FRAMES,
    strict_portable_pe: bool = False,
    package_windows_mod: Any | None = None,
) -> CheckResult:
    """Gate 1: PE icon resource audit reusing package-windows.py::check_pe_icon_resource.

    For local install-desktop-app.py builds (default, strict_portable_pe=False),
    calls check_pe_icon_resource(blob, pe) directly so dynamic CRT imports do not
    cause false failures. Pass --strict-portable-pe for packaged release zips to
    enforce full package-windows.py::check_pe(blob) (static CRT + GUI subsystem).
    """
    started = time.monotonic()
    target = exe_path.name
    if not exe_path.is_file():
        return CheckResult(
            check_id="pe_icon",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"Executable not found: {exe_path}",
            elapsed_s=time.monotonic() - started,
            details=[f"Missing executable path: {exe_path}"],
        )

    try:
        blob = exe_path.read_bytes()
    except OSError as err:
        return CheckResult(
            check_id="pe_icon",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"Cannot read executable: {err}",
            elapsed_s=time.monotonic() - started,
            details=[str(err)],
        )

    try:
        pe = _pe_header_offset(blob)
        pkg = package_windows_mod if package_windows_mod is not None else load_package_windows()
        if strict_portable_pe:
            pkg.check_pe(blob)
        else:
            pkg.check_pe_icon_resource(blob, pe)
        frames, rt_icon_sizes = inspect_pe_icon_frames(blob, pe)
    except (ValueError, RuntimeError, struct.error, OSError) as err:
        return CheckResult(
            check_id="pe_icon",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"PE icon resource check failed: {err}",
            elapsed_s=time.monotonic() - started,
            metrics={"strict_portable_pe": strict_portable_pe},
            details=[str(err)],
        )

    referenced_ids = [frame.resource_id for frame in frames]
    sorted_ref_ids = sorted(referenced_ids)
    expected_ids = list(range(1, expected_frames + 1))
    dimensions = [frame.dimension_label for frame in frames]
    metrics = {
        "frame_count": len(frames),
        "expected_frames": expected_frames,
        "rt_icon_ids": sorted(rt_icon_sizes.keys()),
        "group_referenced_ids": referenced_ids,
        "dimensions": dimensions,
        "strict_portable_pe": strict_portable_pe,
    }

    failures: list[str] = []
    if len(frames) != expected_frames:
        failures.append(
            f"RT_GROUP_ICON frame count is {len(frames)}, expected {expected_frames}"
        )
    if sorted_ref_ids != expected_ids:
        failures.append(
            f"RT_GROUP_ICON references RT_ICON IDs {sorted_ref_ids}, expected {expected_ids}"
        )
    missing_icon_ids = [i for i in expected_ids if i not in rt_icon_sizes]
    if missing_icon_ids:
        failures.append(f"Missing RT_ICON entries for IDs {missing_icon_ids}")

    elapsed_s = time.monotonic() - started
    if failures:
        return CheckResult(
            check_id="pe_icon",
            target=target,
            status=CheckStatus.FAIL,
            summary="; ".join(failures),
            elapsed_s=elapsed_s,
            metrics=metrics,
            details=failures,
        )

    mode_note = " + strict portable PE" if strict_portable_pe else ""
    return CheckResult(
        check_id="pe_icon",
        target=target,
        status=CheckStatus.PASS,
        summary=(
            f"Embedded RT_GROUP_ICON + RT_ICON 1..{expected_frames} "
            f"({', '.join(dimensions)}){mode_note}"
        ),
        elapsed_s=elapsed_s,
        metrics=metrics,
    )


def default_command_runner(cmd: list[str], timeout_s: float) -> CommandResult:
    """Run a CLI command with explicit pipes so Windows GUI-subsystem stdout is captured."""
    started = time.monotonic()
    try:
        completed = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout_s,
            check=False,
        )
        return CommandResult(
            returncode=completed.returncode,
            stdout=completed.stdout,
            stderr=completed.stderr,
            elapsed_s=time.monotonic() - started,
            timed_out=False,
        )
    except subprocess.TimeoutExpired as err:
        out = err.stdout if isinstance(err.stdout, str) else (
            err.stdout.decode("utf-8", errors="replace") if err.stdout else ""
        )
        err_text = err.stderr if isinstance(err.stderr, str) else (
            err.stderr.decode("utf-8", errors="replace") if err.stderr else ""
        )
        return CommandResult(
            returncode=-1,
            stdout=out,
            stderr=err_text,
            elapsed_s=time.monotonic() - started,
            timed_out=True,
        )


def revision_matches(actual: str | None, expected: str) -> bool:
    """Return True if actual revision matches expected (exact or hex prefix >= 7 chars)."""
    if not actual:
        return False
    actual_norm = actual.strip().lower()
    expected_norm = expected.strip().lower()
    if not actual_norm or not expected_norm:
        return False
    if actual_norm == expected_norm:
        return True
    if len(expected_norm) >= 7 and actual_norm.startswith(expected_norm):
        return True
    return False


def run_doctor_check(
    exe_path: Path,
    *,
    expected_rev: str | None = None,
    profile_dir: Path | None = None,
    timeout_s: float = DEFAULT_DOCTOR_TIMEOUT_S,
    runner: CommandRunner | None = None,
) -> CheckResult:
    """Gate 2: Run `fn64.exe --json doctor` and verify engine, revision, and rustc."""
    effective_runner = runner if runner is not None else default_command_runner
    target = exe_path.name
    if not exe_path.is_file():
        return CheckResult(
            check_id="doctor",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"Executable not found: {exe_path}",
            details=[f"Missing executable path: {exe_path}"],
        )

    cmd = [str(exe_path), "--json"]
    if profile_dir is not None:
        cmd.extend(["--profile-dir", str(profile_dir)])
    cmd.append("doctor")

    try:
        res = effective_runner(cmd, timeout_s)
    except OSError as err:
        return CheckResult(
            check_id="doctor",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"Failed to launch doctor command: {err}",
            details=[str(err)],
        )

    if res.timed_out:
        return CheckResult(
            check_id="doctor",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"doctor timed out after {timeout_s:.1f}s",
            elapsed_s=res.elapsed_s,
            details=[f"Command timed out: {' '.join(cmd)}"],
        )

    raw_stdout = res.stdout.strip()
    if res.returncode != 0:
        detail = res.stderr.strip() or raw_stdout or f"exit code {res.returncode}"
        return CheckResult(
            check_id="doctor",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"doctor exited with code {res.returncode}",
            elapsed_s=res.elapsed_s,
            metrics={"returncode": res.returncode},
            details=[detail[:500]],
        )

    try:
        payload = json.loads(raw_stdout)
    except json.JSONDecodeError as err:
        return CheckResult(
            check_id="doctor",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"doctor returned invalid JSON: {err}",
            elapsed_s=res.elapsed_s,
            details=[f"stdout={raw_stdout[:300]!r}", f"stderr={res.stderr.strip()[:200]!r}"],
        )

    if not isinstance(payload, dict):
        return CheckResult(
            check_id="doctor",
            target=target,
            status=CheckStatus.FAIL,
            summary="doctor JSON root must be an object",
            elapsed_s=res.elapsed_s,
            details=[f"Got JSON type: {type(payload).__name__}"],
        )

    engine_error = payload.get("engine_error")
    revision_match = payload.get("revision_match")
    installed_revision = payload.get("installed_revision")
    engine_revision = payload.get("engine_revision")
    rustc = payload.get("rustc")

    metrics = {
        "version": payload.get("version"),
        "platform": payload.get("platform"),
        "engine_revision": engine_revision,
        "installed_revision": installed_revision,
        "revision_match": revision_match,
        "engine_error": engine_error,
        "rustc": rustc,
        "gpu_backends": payload.get("gpu_backends"),
        "cache_bytes": payload.get("cache_bytes"),
    }

    failures: list[str] = []
    if engine_error is not None:
        failures.append(f"engine_error is not None: {engine_error!r}")
    if revision_match is not True:
        failures.append(
            f"revision_match is {revision_match!r}, expected True "
            f"(engine={engine_revision!r}, installed={installed_revision!r})"
        )
    if not isinstance(installed_revision, str) or not installed_revision.strip():
        failures.append(f"installed_revision missing or empty: {installed_revision!r}")
    if expected_rev is not None:
        if not revision_matches(
            installed_revision if isinstance(installed_revision, str) else None,
            expected_rev,
        ):
            failures.append(
                f"installed_revision {installed_revision!r} does not match "
                f"--expected-rev {expected_rev!r}"
            )
        if engine_revision is not None and not revision_matches(
            engine_revision if isinstance(engine_revision, str) else None,
            expected_rev,
        ):
            failures.append(
                f"engine_revision {engine_revision!r} does not match "
                f"--expected-rev {expected_rev!r}"
            )
    if not isinstance(rustc, str) or not rustc.strip():
        failures.append(f"rustc not detected by doctor: {rustc!r}")

    if failures:
        return CheckResult(
            check_id="doctor",
            target=target,
            status=CheckStatus.FAIL,
            summary="; ".join(failures),
            elapsed_s=res.elapsed_s,
            metrics=metrics,
            details=failures,
        )

    short_rev = installed_revision[:12] if isinstance(installed_revision, str) else "unknown"
    return CheckResult(
        check_id="doctor",
        target=target,
        status=CheckStatus.PASS,
        summary=f"rev={short_rev} match=True rustc='{rustc}'",
        elapsed_s=res.elapsed_s,
        metrics=metrics,
    )


_TEXT_RECOMPILE_ROW_RE = re.compile(
    r"^\s*(built|resumed|duplicate|failed)\s+(\d+|-)\s+(\d+(?:\.\d+)?)%\s+(.+?)\s*->\s*(.+?)\s*$",
    re.IGNORECASE,
)
_TEXT_NATIVE_PCT_RE = re.compile(
    r"(?:native(?:_percent| coverage)?\s*[:=]\s*(\d+(?:\.\d+)?)\s*%?|"
    r"(\d+(?:\.\d+)?)\s*%\s*native)",
    re.IGNORECASE,
)


def parse_recompile_output(stdout: str, stderr: str) -> RecompileParsed:
    """Parse `fn64.exe --json recompile` JSON output or fallback human table output."""
    stripped = stdout.strip()
    if stripped:
        try:
            doc = json.loads(stripped)
            if isinstance(doc, dict):
                if "error" in doc and "results" not in doc:
                    return RecompileParsed(
                        status="failed",
                        native_percent=None,
                        functions=None,
                        output_path=None,
                        sha256=None,
                        failed_count=1,
                        error=str(doc["error"]),
                    )
                results = doc.get("results")
                if isinstance(results, list) and results:
                    row = results[0] if isinstance(results[0], dict) else {}
                    raw_pct = row.get("native_percent")
                    pct = float(raw_pct) if isinstance(raw_pct, (int, float)) else None
                    raw_funcs = row.get("functions")
                    funcs = int(raw_funcs) if isinstance(raw_funcs, int) else None
                    raw_failed = doc.get("failed", 0)
                    failed_count = int(raw_failed) if isinstance(raw_failed, int) else 0
                    return RecompileParsed(
                        status=row.get("status") if isinstance(row.get("status"), str) else None,
                        native_percent=pct,
                        functions=funcs,
                        output_path=row.get("output") if isinstance(row.get("output"), str) else None,
                        sha256=row.get("sha256") if isinstance(row.get("sha256"), str) else None,
                        failed_count=failed_count,
                        error=row.get("error") if isinstance(row.get("error"), str) else None,
                    )
        except json.JSONDecodeError:
            pass

    combined = f"{stdout}\n{stderr}"
    for line in combined.splitlines():
        match = _TEXT_RECOMPILE_ROW_RE.match(line)
        if match:
            status = match.group(1).lower()
            funcs_str = match.group(2)
            pct_str = match.group(3)
            out_or_err = match.group(5).strip()
            return RecompileParsed(
                status=status,
                native_percent=float(pct_str),
                functions=int(funcs_str) if funcs_str.isdigit() else None,
                output_path=None if status == "failed" else out_or_err,
                sha256=None,
                failed_count=1 if status == "failed" else 0,
                error=out_or_err if status == "failed" else None,
            )

    pct_match = _TEXT_NATIVE_PCT_RE.search(combined)
    if pct_match:
        pct_text = pct_match.group(1) or pct_match.group(2)
        return RecompileParsed(
            status="built",
            native_percent=float(pct_text),
            functions=None,
            output_path=None,
            sha256=None,
            failed_count=0,
            error=None,
        )

    return RecompileParsed(
        status=None,
        native_percent=None,
        functions=None,
        output_path=None,
        sha256=None,
        failed_count=0,
        error=None,
    )


def run_native_compile_check(
    exe_path: Path,
    rom_path: Path,
    *,
    min_native_pct: float = DEFAULT_MIN_NATIVE_PCT,
    profile_dir: Path | None = None,
    recompile_out: Path | None = None,
    jobs: int | None = None,
    timeout_s: float = DEFAULT_COMPILE_TIMEOUT_S,
    runner: CommandRunner | None = None,
) -> CheckResult:
    """Gate 3: Run `fn64.exe --json recompile <rom>` and assert exit 0 + coverage."""
    effective_runner = runner if runner is not None else default_command_runner
    target = rom_path.name
    if not rom_path.is_file():
        return CheckResult(
            check_id="native_compile",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"ROM file not found: {rom_path}",
            details=[f"Missing literal ROM path: {rom_path}"],
        )

    cmd = [str(exe_path), "--json"]
    if profile_dir is not None:
        cmd.extend(["--profile-dir", str(profile_dir)])
    cmd.extend(["recompile", str(rom_path)])
    if recompile_out is not None:
        cmd.extend(["--out", str(recompile_out)])
    else:
        cmd.append("--into-app-cache")
    if jobs is not None:
        cmd.extend(["--jobs", str(jobs)])

    try:
        res = effective_runner(cmd, timeout_s)
    except OSError as err:
        return CheckResult(
            check_id="native_compile",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"Failed to launch recompile: {err}",
            details=[str(err)],
        )

    if res.timed_out:
        return CheckResult(
            check_id="native_compile",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"recompile timed out after {timeout_s:.1f}s",
            elapsed_s=res.elapsed_s,
            details=[f"Timed out compiling {rom_path}"],
        )

    parsed = parse_recompile_output(res.stdout, res.stderr)
    metrics: dict[str, Any] = {
        "returncode": res.returncode,
        "compile_status": parsed.status,
        "native_percent": parsed.native_percent,
        "min_native_pct": min_native_pct,
        "functions": parsed.functions,
        "compile_elapsed_s": round(res.elapsed_s, 3),
        "output_path": parsed.output_path,
        "sha256": parsed.sha256,
    }

    failures: list[str] = []
    if res.returncode != 0:
        err_hint = parsed.error or res.stderr.strip() or res.stdout.strip()
        failures.append(f"recompile exited with code {res.returncode}: {err_hint[:300]}")
    if parsed.failed_count > 0 or parsed.status == "failed":
        failures.append(f"recompile reported failure: {parsed.error or 'status=failed'}")
    if parsed.native_percent is None:
        failures.append("could not parse native_percent from recompile output")
    elif parsed.native_percent < min_native_pct:
        failures.append(
            f"native coverage {parsed.native_percent:.1f}% < minimum {min_native_pct:.1f}%"
        )

    if failures:
        return CheckResult(
            check_id="native_compile",
            target=target,
            status=CheckStatus.FAIL,
            summary="; ".join(failures),
            elapsed_s=res.elapsed_s,
            metrics=metrics,
            details=failures,
        )

    status_label = parsed.status or "built"
    func_note = f", {parsed.functions} funcs" if parsed.functions is not None else ""
    return CheckResult(
        check_id="native_compile",
        target=target,
        status=CheckStatus.PASS,
        summary=(
            f"{status_label}: {parsed.native_percent:.1f}% native{func_note} "
            f"in {res.elapsed_s:.1f}s"
        ),
        elapsed_s=res.elapsed_s,
        metrics=metrics,
    )


def snapshot_log(primary_path: Path, fallback_path: Path | None = None) -> LogSnapshot:
    """Capture pre-launch byte offsets for fn64.log (and rotated backup) without deleting history."""
    primary_offset = primary_path.stat().st_size if primary_path.is_file() else 0
    rotated_path = primary_path.with_name(primary_path.name + ".1")
    rotated_size = rotated_path.stat().st_size if rotated_path.is_file() else 0
    fallback_offset = (
        fallback_path.stat().st_size
        if fallback_path is not None and fallback_path.is_file()
        else 0
    )
    return LogSnapshot(
        primary_path=primary_path,
        primary_offset=primary_offset,
        rotated_path=rotated_path,
        rotated_size=rotated_size,
        fallback_path=fallback_path,
        fallback_offset=fallback_offset,
    )


def _read_new_bytes(path: Path, offset: int, rotated_path: Path | None = None) -> str:
    chunks: list[bytes] = []
    if path.is_file():
        size = path.stat().st_size
        if size >= offset:
            with path.open("rb") as fh:
                fh.seek(offset)
                chunks.append(fh.read())
        else:
            # fn64.log rotated to fn64.log.1 at 1 MiB during the run.
            if rotated_path is not None and rotated_path.is_file():
                rot_size = rotated_path.stat().st_size
                if rot_size > offset:
                    with rotated_path.open("rb") as fh:
                        fh.seek(offset)
                        chunks.append(fh.read())
            chunks.append(path.read_bytes())
    return b"".join(chunks).decode("utf-8", errors="replace")


def read_new_log_lines(snapshot: LogSnapshot) -> tuple[list[str], Path]:
    """Read ONLY lines appended to fn64.log since `snapshot`, handling 1 MiB rotation."""
    text = _read_new_bytes(
        snapshot.primary_path,
        snapshot.primary_offset,
        rotated_path=snapshot.rotated_path,
    )
    if text:
        return text.splitlines(), snapshot.primary_path
    if snapshot.fallback_path is not None:
        fallback_rotated = snapshot.fallback_path.with_name(snapshot.fallback_path.name + ".1")
        fallback_text = _read_new_bytes(
            snapshot.fallback_path,
            snapshot.fallback_offset,
            rotated_path=fallback_rotated,
        )
        if fallback_text:
            return fallback_text.splitlines(), snapshot.fallback_path
    return [], snapshot.primary_path


_ROM_LAUNCH_RE = re.compile(r"\brom_launch\b")
_SESSION_EXIT_RE = re.compile(r"\bsession_exit\b")
_LANE_RE = re.compile(r"\blane=(.+?)(?=\s+[A-Za-z_][A-Za-z0-9_]*=|$)")
_MODE_RE = re.compile(r"\b(?:mode|engine)\s*[:=]\s*([A-Za-z0-9_-]+)")
_P95_RE = re.compile(r"\bp95(?:_ms)?\s*[:=]\s*(\d+(?:\.\d+)?)\s*(?:ms(?:/f)?)?\b", re.IGNORECASE)
_P99_RE = re.compile(r"\bp99(?:_ms)?\s*[:=]\s*(\d+(?:\.\d+)?)\s*(?:ms(?:/f)?)?\b", re.IGNORECASE)
_AVG_RE = re.compile(
    r"\bavg(?:_ms)?(?:\s*[:=]\s*|\s+)(\d+(?:\.\d+)?)\s*(?:ms(?:/f)?)?\b",
    re.IGNORECASE,
)
_MAX_MS_RE = re.compile(r"\bmax_ms\s*[:=]\s*(\d+(?:\.\d+)?)\b", re.IGNORECASE)
_FPS_RE = re.compile(r"\bfps\s*[:=]\s*(\d+(?:\.\d+)?)\b", re.IGNORECASE)
_FIELDS_RE = re.compile(r"\bfields\s*[:=]\s*(\d+)\b", re.IGNORECASE)
_OVER_BUDGET_RE = re.compile(r"\bover_budget\s*[:=]\s*(\d+)\b", re.IGNORECASE)
_UNDERRUN_KV_RE = re.compile(
    r"\b(?:audio_)?underrun(?:s|_events|_count|_sample_slots)?\s*[:=]\s*(\d+)\b",
    re.IGNORECASE,
)
_GAP_PUMPS_RE = re.compile(r"\bgap_pumps\s*[:=]\s*(\d+)\b", re.IGNORECASE)
_RENDERER_RE = re.compile(r"\brenderer=([A-Za-z0-9_-]+)")
_ADAPTER_RE = re.compile(r'\badapter="([^"]*)"')
_BACKEND_RE = re.compile(r"\bbackend=([A-Za-z0-9_-]+)")
_TITLE_QUOTED_RE = re.compile(r'\b(?:window_title|display_title|title)="([^"]+)"')
_TITLE_UNQUOTED_RE = re.compile(
    r"\b(?:window_title|display_title|title)=([^\"'\s][^=]*?)(?=\s+[A-Za-z_][A-Za-z0-9_]*=|$)"
)
_ERROR_TAG_RE = re.compile(r"\[ERROR\]")
_PANIC_RE = re.compile(r"(?:\[panic\]|\bpanicked\b|panic!)", re.IGNORECASE)


def analyze_live_boot_log(
    log_lines: list[str],
    *,
    stderr_text: str = "",
) -> LiveLogAnalysis:
    """Parse new fn64.log lines (and optional stderr) for lane, errors, perf, underruns, titles."""
    detected_lanes: list[str] = []
    rom_launch_lanes: list[str] = []
    detected_modes: list[str] = []
    error_lines: list[str] = []
    panic_lines: list[str] = []
    logged_titles: list[str] = []

    rom_launch_seen = False
    session_exit_seen = False
    p95_ms: float | None = None
    p99_ms: float | None = None
    avg_ms: float | None = None
    max_ms: float | None = None
    fps: float | None = None
    fields: int | None = None
    over_budget: int | None = None
    underruns: int | None = None
    renderer: str | None = None
    adapter: str | None = None
    backend: str | None = None

    for line in log_lines:
        if _ERROR_TAG_RE.search(line):
            error_lines.append(line)
        if _PANIC_RE.search(line):
            panic_lines.append(line)

        is_rom_launch = bool(_ROM_LAUNCH_RE.search(line))
        if is_rom_launch:
            rom_launch_seen = True
        if _SESSION_EXIT_RE.search(line):
            session_exit_seen = True

        lane_match = _LANE_RE.search(line)
        if lane_match:
            lane_val = lane_match.group(1).strip()
            if lane_val not in detected_lanes:
                detected_lanes.append(lane_val)
            if is_rom_launch and lane_val not in rom_launch_lanes:
                rom_launch_lanes.append(lane_val)

        for mode_match in _MODE_RE.finditer(line):
            mode_val = mode_match.group(1).strip()
            if mode_val not in detected_modes:
                detected_modes.append(mode_val)

        p95_match = _P95_RE.search(line)
        if p95_match:
            val = float(p95_match.group(1))
            p95_ms = val if p95_ms is None else max(p95_ms, val)

        p99_match = _P99_RE.search(line)
        if p99_match:
            val = float(p99_match.group(1))
            p99_ms = val if p99_ms is None else max(p99_ms, val)

        avg_match = _AVG_RE.search(line)
        if avg_match:
            avg_ms = float(avg_match.group(1))

        max_match = _MAX_MS_RE.search(line)
        if max_match:
            val = float(max_match.group(1))
            max_ms = val if max_ms is None else max(max_ms, val)

        fps_match = _FPS_RE.search(line)
        if fps_match:
            fps = float(fps_match.group(1))

        fields_match = _FIELDS_RE.search(line)
        if fields_match:
            fields = int(fields_match.group(1))

        ob_match = _OVER_BUDGET_RE.search(line)
        if ob_match:
            over_budget = int(ob_match.group(1))

        for ur_match in _UNDERRUN_KV_RE.finditer(line):
            ur_val = int(ur_match.group(1))
            underruns = ur_val if underruns is None else max(underruns, ur_val)

        gap_match = _GAP_PUMPS_RE.search(line)
        if gap_match:
            gap_val = int(gap_match.group(1))
            underruns = gap_val if underruns is None else max(underruns, gap_val)

        ren_match = _RENDERER_RE.search(line)
        if ren_match:
            renderer = ren_match.group(1)

        adp_match = _ADAPTER_RE.search(line)
        if adp_match:
            adapter = adp_match.group(1)

        bak_match = _BACKEND_RE.search(line)
        if bak_match:
            backend = bak_match.group(1)

        title_match = _TITLE_QUOTED_RE.search(line) or _TITLE_UNQUOTED_RE.search(line)
        if title_match:
            title_val = title_match.group(1).strip()
            if title_val and title_val not in logged_titles:
                logged_titles.append(title_val)

    for err_line in stderr_text.splitlines():
        if _PANIC_RE.search(err_line) and err_line not in panic_lines:
            panic_lines.append(err_line)
        if _ERROR_TAG_RE.search(err_line) and err_line not in error_lines:
            error_lines.append(err_line)

    # Require an explicit `rom_launch ... lane=Native AOT` line; never fall back
    # to startup banner `mode=native`, which only reflects binary build type.
    has_instant_play = any(lane.lower() == "instant play" for lane in detected_lanes)
    has_native_rom_launch = any(lane.lower() == "native aot" for lane in rom_launch_lanes)
    native_lane_confirmed = has_native_rom_launch and not has_instant_play

    return LiveLogAnalysis(
        line_count=len(log_lines),
        rom_launch_seen=rom_launch_seen,
        session_exit_seen=session_exit_seen,
        native_lane_confirmed=native_lane_confirmed,
        detected_lanes=detected_lanes,
        detected_modes=detected_modes,
        error_lines=error_lines,
        panic_lines=panic_lines,
        p95_ms=p95_ms,
        p99_ms=p99_ms,
        avg_ms=avg_ms,
        max_ms=max_ms,
        fps=fps,
        fields=fields,
        over_budget=over_budget,
        underruns=underruns,
        renderer=renderer,
        adapter=adapter,
        backend=backend,
        logged_titles=logged_titles,
    )


def normalize_window_title(title: str) -> str:
    """Strip fn64 runtime window status suffix (`Title -- Paused` / em-dash) to base title."""
    cleaned = title.strip()
    for sep in (" \u2014 ", " -- "):
        if sep in cleaned:
            cleaned = cleaned.split(sep, 1)[0].strip()
    return cleaned


def lookup_manifest_title(
    rom_sha256: str | None,
    *,
    profile_dir: Path | None = None,
    data_dir: Path | None = None,
    env: dict[str, str] | None = None,
    platform: str | None = None,
    home: Path | None = None,
) -> str | None:
    """Look up curated title from profile art-manifest.json or library-index.json by exact SHA."""
    if not rom_sha256:
        return None
    sha_lower = rom_sha256.strip().lower()
    root = profile_dir if profile_dir is not None else (
        data_dir if data_dir is not None else default_data_dir(env, platform=platform, home=home)
    )

    manifest_path = root / "cache" / "art-manifest.json"
    if manifest_path.is_file():
        try:
            doc = json.loads(manifest_path.read_text(encoding="utf-8"))
            entries = doc.get("entries") if isinstance(doc, dict) else None
            if isinstance(entries, list):
                for entry in entries:
                    if not isinstance(entry, dict):
                        continue
                    entry_sha = entry.get("sha256")
                    entry_title = entry.get("title")
                    if (
                        isinstance(entry_sha, str)
                        and entry_sha.strip().lower() == sha_lower
                        and isinstance(entry_title, str)
                        and entry_title.strip()
                    ):
                        return entry_title.strip()
        except (OSError, ValueError):
            pass

    index_path = root / "library-index.json"
    if index_path.is_file():
        try:
            doc = json.loads(index_path.read_text(encoding="utf-8"))
            hb = doc.get("homebrew_metadata") if isinstance(doc, dict) else None
            if isinstance(hb, dict):
                meta = hb.get(sha_lower)
                if isinstance(meta, dict):
                    title = meta.get("title")
                    if isinstance(title, str) and title.strip():
                        return title.strip()
        except (OSError, ValueError):
            pass

    return None


def compute_rom_sha256(rom_path: Path) -> str | None:
    """Compute normalized big-endian (.z64) SHA-256 of an N64 ROM file on disk."""
    try:
        data = rom_path.read_bytes()
    except OSError:
        return None
    if len(data) >= 4 and len(data) % 4 == 0:
        magic = data[:4]
        if magic == b"\x37\x80\x40\x12":
            # Byte-swapped .v64 -> big-endian .z64.
            buf = bytearray(data)
            buf[0::2], buf[1::2] = buf[1::2], buf[0::2]
            data = bytes(buf)
        elif magic == b"\x40\x12\x37\x80":
            # Little-endian word-swapped .n64 -> big-endian .z64.
            buf = bytearray(data)
            buf[0::4], buf[1::4], buf[2::4], buf[3::4] = (
                buf[3::4],
                buf[2::4],
                buf[1::4],
                buf[0::4],
            )
            data = bytes(buf)
    return hashlib.sha256(data).hexdigest()


def resolve_aot_cache_dir(
    rom_sha256: str,
    *,
    profile_dir: Path | None = None,
    data_dir: Path | None = None,
    env: dict[str, str] | None = None,
    platform: str | None = None,
    home: Path | None = None,
) -> Path:
    """Return `<root>/aot-cache/<rom_sha256>` matching crates/fn64-shell/src/profile_paths.rs."""
    root = profile_dir if profile_dir is not None else (
        data_dir if data_dir is not None else default_data_dir(env, platform=platform, home=home)
    )
    return root / "aot-cache" / rom_sha256.strip().lower()


def _read_tail_lines(path: Path, max_lines: int = DEFAULT_BUILD_LOG_TAIL_LINES) -> list[str]:
    if not path.is_file():
        return []
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    lines = [line.rstrip() for line in text.splitlines() if line.strip()]
    return lines[-max_lines:] if len(lines) > max_lines else lines


def _is_native_child_exe_name(name_lower: str) -> bool:
    return (
        name_lower in ("game.exe", "fn64.exe")
        or (name_lower.startswith("fn64-") and name_lower.endswith(".exe"))
    )


def _win32_snapshot_processes() -> list[tuple[int, int, str]]:
    """Enumerate (pid, ppid, exe_basename_lower) on Windows using Toolhelp32."""
    import ctypes
    from ctypes import wintypes

    TH32CS_SNAPPROCESS = 0x0000_0002
    INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value
    MAX_PATH = 260

    class PROCESSENTRY32W(ctypes.Structure):
        _fields_ = [
            ("dwSize", wintypes.DWORD),
            ("cntUsage", wintypes.DWORD),
            ("th32ProcessID", wintypes.DWORD),
            ("th32DefaultHeapID", ctypes.c_void_p),
            ("th32ModuleID", wintypes.DWORD),
            ("cntThreads", wintypes.DWORD),
            ("th32ParentProcessID", wintypes.DWORD),
            ("pcPriClassBase", wintypes.LONG),
            ("dwFlags", wintypes.DWORD),
            ("szExeFile", wintypes.WCHAR * MAX_PATH),
        ]

    kernel32 = ctypes.windll.kernel32
    kernel32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    kernel32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
    kernel32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
    kernel32.Process32FirstW.restype = wintypes.BOOL
    kernel32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
    kernel32.Process32NextW.restype = wintypes.BOOL
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL

    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == INVALID_HANDLE_VALUE or not snap:
        return []
    rows: list[tuple[int, int, str]] = []
    try:
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        ok = kernel32.Process32FirstW(snap, ctypes.byref(entry))
        while ok:
            rows.append((int(entry.th32ProcessID), int(entry.th32ParentProcessID), entry.szExeFile.lower()))
            ok = kernel32.Process32NextW(snap, ctypes.byref(entry))
    finally:
        kernel32.CloseHandle(snap)
    return rows


def _win32_process_image_path(pid: int) -> str | None:
    import ctypes
    from ctypes import wintypes

    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    kernel32 = ctypes.windll.kernel32
    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.QueryFullProcessImageNameW.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPWSTR,
        ctypes.POINTER(wintypes.DWORD),
    ]
    kernel32.QueryFullProcessImageNameW.restype = wintypes.BOOL
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL

    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return None
    try:
        size = wintypes.DWORD(1024)
        buf = ctypes.create_unicode_buffer(size.value)
        if kernel32.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)):
            return buf.value
        return None
    finally:
        kernel32.CloseHandle(handle)


def _win32_enum_windows_for_pids(pids: set[int]) -> list[tuple[int, int, str, bool]]:
    """Return [(hwnd, pid, window_title, is_visible)] for top-level windows of `pids`."""
    import ctypes
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    WNDENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    user32.EnumWindows.argtypes = [WNDENUMPROC, wintypes.LPARAM]
    user32.EnumWindows.restype = wintypes.BOOL
    user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
    user32.GetWindowThreadProcessId.restype = wintypes.DWORD
    user32.IsWindowVisible.argtypes = [wintypes.HWND]
    user32.IsWindowVisible.restype = wintypes.BOOL
    user32.GetWindowTextLengthW.argtypes = [wintypes.HWND]
    user32.GetWindowTextLengthW.restype = wintypes.INT
    user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, wintypes.INT]
    user32.GetWindowTextW.restype = wintypes.INT

    results: list[tuple[int, int, str, bool]] = []

    def callback(hwnd: int, _lparam: int) -> bool:
        proc_id = wintypes.DWORD(0)
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(proc_id))
        pid = int(proc_id.value)
        if pid in pids:
            visible = bool(user32.IsWindowVisible(hwnd))
            length = user32.GetWindowTextLengthW(hwnd)
            title = ""
            if length > 0:
                buf = ctypes.create_unicode_buffer(length + 1)
                user32.GetWindowTextW(hwnd, buf, length + 1)
                title = buf.value
            results.append((int(hwnd), pid, title, visible))
        return True

    user32.EnumWindows(WNDENUMPROC(callback), 0)
    return results


def _win32_post_wm_close(hwnd: int) -> bool:
    import ctypes
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    user32.PostMessageW.argtypes = [
        wintypes.HWND,
        wintypes.UINT,
        wintypes.WPARAM,
        wintypes.LPARAM,
    ]
    user32.PostMessageW.restype = wintypes.BOOL
    return bool(user32.PostMessageW(hwnd, WM_CLOSE, 0, 0))


def _win32_terminate_pid(pid: int) -> bool:
    import ctypes
    from ctypes import wintypes

    PROCESS_TERMINATE = 0x0001
    kernel32 = ctypes.windll.kernel32
    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.TerminateProcess.argtypes = [wintypes.HANDLE, wintypes.UINT]
    kernel32.TerminateProcess.restype = wintypes.BOOL
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL

    handle = kernel32.OpenProcess(PROCESS_TERMINATE, False, pid)
    if not handle:
        return False
    try:
        return bool(kernel32.TerminateProcess(handle, 1))
    finally:
        kernel32.CloseHandle(handle)


def _read_bounded_temp_stream(handle: Any, max_bytes: int = MAX_CAPTURED_STDIO_BYTES) -> str:
    handle.flush()
    handle.seek(0, os.SEEK_END)
    size = handle.tell()
    if size > max_bytes:
        handle.seek(size - max_bytes)
    else:
        handle.seek(0)
    return handle.read().decode("utf-8", errors="replace")


def default_live_session_runner(
    cmd: list[str],
    duration_s: float,
    close_grace_s: float,
    expected_native_exe: Path | None,
) -> LiveSessionOutcome:
    """Launch fn64 live-GPU session, collect window titles, close cleanly via WM_CLOSE."""
    started = time.monotonic()
    is_windows = sys.platform.startswith("win")
    preexisting_pids: set[int] = set()
    if is_windows:
        preexisting_pids = {pid for pid, _, _ in _win32_snapshot_processes()}

    expected_native_norm = (
        str(expected_native_exe.resolve()).lower()
        if expected_native_exe is not None
        else None
    )

    # Redirect child stdout/stderr to temporary files rather than unread pipes
    # so verbose runtime output can never fill the OS pipe buffer and deadlock.
    with (
        tempfile.TemporaryFile(mode="w+b") as stdout_file,
        tempfile.TemporaryFile(mode="w+b") as stderr_file,
    ):
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=stdout_file,
            stderr=stderr_file,
        )

        tracked_pids: set[int] = {proc.pid}
        observed_titles: list[str] = []
        early_exit = False
        forced_terminate = False
        close_messages_sent = 0

        def refresh_windows_and_children() -> tuple[set[int], list[tuple[int, int, str, bool]]]:
            if not is_windows:
                alive = {proc.pid} if proc.poll() is None else set()
                return alive, []
            snap = _win32_snapshot_processes()
            live_map = {pid: (ppid, name) for pid, ppid, name in snap}
            changed = True
            while changed:
                changed = False
                for pid, (ppid, name) in live_map.items():
                    if pid in tracked_pids:
                        continue
                    if ppid in tracked_pids:
                        tracked_pids.add(pid)
                        changed = True
                    elif pid not in preexisting_pids and _is_native_child_exe_name(name):
                        img = _win32_process_image_path(pid)
                        if img:
                            img_norm = img.lower()
                            if (
                                expected_native_norm is not None
                                and img_norm == expected_native_norm
                            ) or (
                                "aot-cache" in img_norm
                                and (name == "game.exe" or name.startswith("fn64-"))
                            ):
                                tracked_pids.add(pid)
                                changed = True
            alive_pids = {pid for pid in tracked_pids if pid in live_map}
            windows = _win32_enum_windows_for_pids(alive_pids) if alive_pids else []
            for _, _, title, visible in windows:
                if not visible:
                    continue
                clean = title.strip()
                if clean and clean not in observed_titles:
                    observed_titles.append(clean)
            return alive_pids, windows

        deadline = started + max(0.0, duration_s)
        handoff_deadline = started + min(duration_s, RELAUNCH_HANDOFF_GRACE_S)
        while time.monotonic() < deadline:
            alive_pids, _ = refresh_windows_and_children()
            if not alive_pids:
                rc = proc.poll()
                if rc is not None and rc != 0:
                    early_exit = True
                    break
                if time.monotonic() >= handoff_deadline:
                    early_exit = True
                    break
            time.sleep(0.2)

        alive_pids, windows = refresh_windows_and_children()
        if alive_pids:
            if is_windows:
                close_targets = [w for w in windows if w[3]] or windows
                for hwnd, _, _, _ in close_targets:
                    if _win32_post_wm_close(hwnd):
                        close_messages_sent += 1
            else:
                try:
                    proc.terminate()
                    close_messages_sent = 1
                except OSError:
                    pass

            grace_deadline = time.monotonic() + max(0.5, close_grace_s)
            while time.monotonic() < grace_deadline:
                alive_pids, _ = refresh_windows_and_children()
                if not alive_pids:
                    break
                time.sleep(0.2)

            alive_pids, _ = refresh_windows_and_children()
            if alive_pids:
                forced_terminate = True
                if is_windows:
                    for pid in sorted(alive_pids):
                        _win32_terminate_pid(pid)
                else:
                    try:
                        proc.kill()
                    except OSError:
                        pass

        try:
            proc.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            forced_terminate = True
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                pass

        # Brief settle window so final session_exit line flushes to fn64.log.
        time.sleep(0.2)
        stdout_text = _read_bounded_temp_stream(stdout_file)
        stderr_text = _read_bounded_temp_stream(stderr_file)

    return LiveSessionOutcome(
        returncode=proc.returncode,
        stdout=stdout_text,
        stderr=stderr_text,
        elapsed_s=time.monotonic() - started,
        observed_window_titles=observed_titles,
        forced_terminate=forced_terminate,
        early_exit=early_exit,
        close_messages_sent=close_messages_sent,
    )


def run_live_boot_check(
    exe_path: Path,
    rom_path: Path,
    *,
    duration_s: float = DEFAULT_DURATION_S,
    close_grace_s: float = DEFAULT_CLOSE_GRACE_S,
    max_p95_ms: float = DEFAULT_MAX_P95_MS,
    expect_title: str | None = None,
    expected_native_exe: Path | None = None,
    rom_sha256: str | None = None,
    profile_dir: Path | None = None,
    data_dir: Path | None = None,
    log_path: Path | None = None,
    live_runner: LiveSessionRunner | None = None,
    env: dict[str, str] | None = None,
    platform: str | None = None,
    home: Path | None = None,
) -> CheckResult:
    """Gate 4: Launch live-GPU Native AOT run, cleanly close, and audit new fn64.log lines."""
    effective_live_runner = (
        live_runner if live_runner is not None else default_live_session_runner
    )
    target = rom_path.name
    if not rom_path.is_file():
        return CheckResult(
            check_id="live_boot",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"ROM file not found: {rom_path}",
            details=[f"Missing literal ROM path: {rom_path}"],
        )

    primary_log, fallback_log = resolve_log_paths(
        log_path=log_path,
        profile_dir=profile_dir,
        data_dir=data_dir,
        env=env,
        platform=platform,
        home=home,
    )
    snap = snapshot_log(primary_log, fallback_log)

    # Note: fn64-shell launches cached Native AOT automatically via --rom + --build-first
    # (there is no --engine CLI flag in crates/fn64-shell/src/cli.rs).
    cmd = [str(exe_path)]
    if profile_dir is not None:
        cmd.extend(["--profile-dir", str(profile_dir)])
    cmd.extend(["--rom", str(rom_path), "--build-first"])

    try:
        outcome = effective_live_runner(cmd, duration_s, close_grace_s, expected_native_exe)
    except OSError as err:
        return CheckResult(
            check_id="live_boot",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"Failed to launch live_boot session: {err}",
            details=[str(err)],
        )

    new_lines, active_log_path = read_new_log_lines(snap)
    analysis = analyze_live_boot_log(new_lines, stderr_text=outcome.stderr)

    effective_sha = rom_sha256 or compute_rom_sha256(rom_path)
    manifest_title = lookup_manifest_title(
        effective_sha,
        profile_dir=profile_dir,
        data_dir=data_dir,
        env=env,
        platform=platform,
        home=home,
    )

    candidate_titles: list[tuple[str, str]] = []
    for raw_win_title in outcome.observed_window_titles:
        candidate_titles.append(("window", normalize_window_title(raw_win_title)))
    for log_title in analysis.logged_titles:
        candidate_titles.append(("log", normalize_window_title(log_title)))
    if manifest_title is not None:
        candidate_titles.append(("manifest", manifest_title))

    metrics: dict[str, Any] = {
        "log_path": str(active_log_path),
        "new_log_lines": analysis.line_count,
        "rom_launch_seen": analysis.rom_launch_seen,
        "session_exit_seen": analysis.session_exit_seen,
        "native_lane_confirmed": analysis.native_lane_confirmed,
        "detected_lanes": analysis.detected_lanes,
        "detected_modes": analysis.detected_modes,
        "error_count": len(analysis.error_lines),
        "panic_count": len(analysis.panic_lines),
        "p95_ms": analysis.p95_ms,
        "p99_ms": analysis.p99_ms,
        "avg_ms": analysis.avg_ms,
        "max_ms": analysis.max_ms,
        "fps": analysis.fps,
        "fields": analysis.fields,
        "over_budget": analysis.over_budget,
        "underruns": analysis.underruns,
        "max_p95_ms": max_p95_ms,
        "renderer": analysis.renderer,
        "adapter": analysis.adapter,
        "backend": analysis.backend,
        "observed_window_titles": outcome.observed_window_titles,
        "manifest_title": manifest_title,
        "forced_terminate": outcome.forced_terminate,
        "early_exit": outcome.early_exit,
        "returncode": outcome.returncode,
    }

    failures: list[str] = []
    if analysis.line_count == 0:
        failures.append(f"no new fn64.log lines recorded at {active_log_path}")
    if not analysis.native_lane_confirmed:
        lane_desc = ", ".join(analysis.detected_lanes) if analysis.detected_lanes else "none"
        mode_desc = ", ".join(analysis.detected_modes) if analysis.detected_modes else "none"
        failures.append(
            "explicit rom_launch lane=Native AOT not confirmed "
            f"(rom_launch_seen={analysis.rom_launch_seen}, lanes=[{lane_desc}], modes=[{mode_desc}])"
        )
    if outcome.early_exit:
        failures.append("session exited prematurely before the live run window completed")
    if outcome.forced_terminate:
        failures.append("session ignored WM_CLOSE and required forced termination")
    if analysis.error_lines:
        failures.append(
            f"{len(analysis.error_lines)} [ERROR] line(s) in fn64.log: "
            f"{analysis.error_lines[0][:200]}"
        )
    if analysis.panic_lines:
        failures.append(
            f"{len(analysis.panic_lines)} panic line(s) detected: "
            f"{analysis.panic_lines[0][:200]}"
        )
    if not analysis.session_exit_seen:
        failures.append(
            "missing session_exit perf summary in fn64.log (clean window close telemetry not recorded)"
        )
    if analysis.p95_ms is None:
        failures.append(
            f"missing p95_ms metric in fn64.log (cannot verify p95_ms <= {max_p95_ms:.2f} ms gate)"
        )
    elif analysis.p95_ms > max_p95_ms:
        failures.append(
            f"p95 frame time {analysis.p95_ms:.2f} ms > limit {max_p95_ms:.2f} ms"
        )
    if analysis.underruns is not None and analysis.underruns > 0:
        failures.append(f"audio underruns={analysis.underruns} (expected 0)")
    if outcome.returncode not in (0, None) and not outcome.forced_terminate:
        failures.append(f"fn64 process exited non-zero: {outcome.returncode}")

    if expect_title is not None:
        expected_norm = expect_title.strip()
        observed_values = [val for _, val in candidate_titles]
        if not candidate_titles:
            failures.append(
                f"expected title {expected_norm!r} could not be observed "
                "(no window title, log title, or manifest entry)"
            )
        else:
            # Prefer live window title as authoritative when present; otherwise log/manifest.
            window_titles = [val for src, val in candidate_titles if src == "window"]
            authoritative = window_titles if window_titles else observed_values
            if not any(val == expected_norm for val in authoritative):
                failures.append(
                    f"title mismatch: expected {expected_norm!r}, "
                    f"observed {authoritative!r}"
                )

    if failures:
        return CheckResult(
            check_id="live_boot",
            target=target,
            status=CheckStatus.FAIL,
            summary="; ".join(failures),
            elapsed_s=outcome.elapsed_s,
            metrics=metrics,
            details=failures,
        )

    summary_parts = ["lane=Native AOT", "0 errors"]
    if analysis.p95_ms is not None:
        summary_parts.append(f"p95={analysis.p95_ms:.2f}ms")
    if analysis.avg_ms is not None:
        summary_parts.append(f"avg={analysis.avg_ms:.2f}ms")
    if analysis.fps is not None:
        summary_parts.append(f"fps={analysis.fps:.1f}")
    if analysis.underruns is not None:
        summary_parts.append(f"underruns={analysis.underruns}")
    if expect_title is not None:
        summary_parts.append(f"title='{expect_title.strip()}'")
    return CheckResult(
        check_id="live_boot",
        target=target,
        status=CheckStatus.PASS,
        summary=", ".join(summary_parts),
        elapsed_s=outcome.elapsed_s,
        metrics=metrics,
    )


def _inspect_aot_cache_dir(
    cache_dir: Path,
    rom_sha256: str,
    *,
    expected_rev: str | None,
) -> tuple[list[str], dict[str, Any]]:
    """Audit `<data_dir>/aot-cache/<rom_sha>/` for failed.json, crashed.json, and receipt."""
    failures: list[str] = []
    sha_lower = rom_sha256.strip().lower()
    failed_path = cache_dir / "failed.json"
    crashed_path = cache_dir / "crashed.json"
    build_log_path = cache_dir / "build.log"
    receipt_path = cache_dir / f"fn64-{sha_lower}.json"
    exe_win = cache_dir / f"fn64-{sha_lower}.exe"
    exe_unix = cache_dir / f"fn64-{sha_lower}"
    cached_exe = exe_win if exe_win.is_file() else (exe_unix if exe_unix.is_file() else None)

    metrics: dict[str, Any] = {
        "cache_dir": str(cache_dir),
        "rom_sha256": sha_lower,
        "failed_json_present": failed_path.is_file(),
        "failed_reason": None,
        "crashed_json_present": crashed_path.is_file(),
        "crashed_reason": None,
        "build_log_path": str(build_log_path) if build_log_path.is_file() else None,
        "build_log_tail": [],
        "receipt_path": str(receipt_path),
        "receipt_present": receipt_path.is_file(),
        "receipt_engine_revision": None,
        "cached_native_exe": str(cached_exe) if cached_exe is not None else None,
    }

    if failed_path.is_file():
        reason = "unknown (could not parse failed.json)"
        failed_rev = None
        try:
            doc = json.loads(failed_path.read_text(encoding="utf-8"))
            if isinstance(doc, dict):
                if isinstance(doc.get("reason"), str) and doc["reason"].strip():
                    reason = doc["reason"].strip()
                if isinstance(doc.get("engine_revision"), str):
                    failed_rev = doc["engine_revision"].strip()
        except (OSError, ValueError) as err:
            reason = f"unreadable failed.json: {err}"
        metrics["failed_reason"] = reason
        if failed_rev is not None:
            metrics["failed_engine_revision"] = failed_rev
        tail = _read_tail_lines(build_log_path)
        metrics["build_log_tail"] = tail
        msg = f"failed.json present in {cache_dir}: reason={reason!r}"
        if failed_rev:
            msg += f" (engine_revision={failed_rev})"
        failures.append(msg)
        if tail:
            failures.append(
                f"build.log tail ({len(tail)} line(s) from {build_log_path}):\n"
                + "\n".join(f"        {line}" for line in tail)
            )
        else:
            failures.append(f"build.log not present or empty at {build_log_path}")

    if crashed_path.is_file():
        crash_reason = "unknown"
        try:
            doc = json.loads(crashed_path.read_text(encoding="utf-8"))
            if isinstance(doc, dict) and isinstance(doc.get("reason"), str):
                crash_reason = doc["reason"].strip()
        except (OSError, ValueError) as err:
            crash_reason = f"unreadable crashed.json: {err}"
        metrics["crashed_reason"] = crash_reason
        failures.append(f"crashed.json present in {cache_dir}: reason={crash_reason!r}")

    if not receipt_path.is_file():
        failures.append(f"missing AOT receipt {receipt_path.name} in {cache_dir}")
    else:
        try:
            receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as err:
            failures.append(f"invalid AOT receipt {receipt_path.name}: {err}")
        else:
            if not isinstance(receipt, dict):
                failures.append(f"AOT receipt {receipt_path.name} root must be a JSON object")
            else:
                rec_rev = receipt.get("engine_revision")
                metrics["receipt_engine_revision"] = rec_rev
                metrics["receipt_schema"] = receipt.get("schema")
                metrics["receipt_build_secs"] = receipt.get("build_secs")
                if not isinstance(rec_rev, str) or not rec_rev.strip():
                    failures.append(
                        f"AOT receipt {receipt_path.name} missing engine_revision"
                    )
                elif expected_rev is not None and not revision_matches(rec_rev, expected_rev):
                    failures.append(
                        f"AOT receipt {receipt_path.name} engine_revision {rec_rev!r} "
                        f"does not match expected revision {expected_rev!r}"
                    )

    if cached_exe is None:
        failures.append(
            f"missing cached native executable fn64-{sha_lower}[.exe] in {cache_dir}"
        )

    return failures, metrics


def run_inapp_aot_handoff_check(
    exe_path: Path,
    rom_path: Path,
    *,
    expected_rev: str | None = None,
    rom_sha256: str | None = None,
    handoff_duration_s: float = DEFAULT_HANDOFF_DURATION_S,
    close_grace_s: float = DEFAULT_CLOSE_GRACE_S,
    skip_relaunch: bool = False,
    profile_dir: Path | None = None,
    data_dir: Path | None = None,
    log_path: Path | None = None,
    live_runner: LiveSessionRunner | None = None,
    env: dict[str, str] | None = None,
    platform: str | None = None,
    home: Path | None = None,
) -> CheckResult:
    """Gate 4b: Verify `%APPDATA%\\fn64\\aot-cache\\<rom_sha>\\` health and `fn64.exe play` handoff.

    Catches silent in-app background build failures (such as Windows MAX_PATH LNK1104
    writing `failed.json` and causing fallback to `lane=Instant Play`):
      1. Fails loudly if `failed.json` (or `crashed.json`) exists, reporting its `reason`
         and the tail of `build.log`.
      2. Asserts `fn64-<rom_sha>.json` receipt exists and matches `--expected-rev`.
      3. Unless `skip_relaunch=True`, relaunches `fn64.exe play <rom>` and asserts
         new `fn64.log` lines report `lane=Native AOT` (never `lane=Instant Play`)
         with zero `[ERROR]`/panic lines.
    """
    started = time.monotonic()
    target = rom_path.name
    if not rom_path.is_file():
        return CheckResult(
            check_id="inapp_aot_handoff",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"ROM file not found: {rom_path}",
            elapsed_s=time.monotonic() - started,
            details=[f"Missing literal ROM path: {rom_path}"],
        )

    effective_sha = rom_sha256 or compute_rom_sha256(rom_path)
    if not effective_sha:
        return CheckResult(
            check_id="inapp_aot_handoff",
            target=target,
            status=CheckStatus.FAIL,
            summary=f"Could not compute ROM SHA-256 for {rom_path}",
            elapsed_s=time.monotonic() - started,
            details=[f"Failed to read ROM bytes from {rom_path}"],
        )

    cache_dir = resolve_aot_cache_dir(
        effective_sha,
        profile_dir=profile_dir,
        data_dir=data_dir,
        env=env,
        platform=platform,
        home=home,
    )
    failures, metrics = _inspect_aot_cache_dir(
        cache_dir,
        effective_sha,
        expected_rev=expected_rev,
    )
    metrics["relaunch_executed"] = False

    if not skip_relaunch:
        effective_live_runner = (
            live_runner if live_runner is not None else default_live_session_runner
        )
        primary_log, fallback_log = resolve_log_paths(
            log_path=log_path,
            profile_dir=profile_dir,
            data_dir=data_dir,
            env=env,
            platform=platform,
            home=home,
        )
        snap = snapshot_log(primary_log, fallback_log)

        cmd = [str(exe_path)]
        if profile_dir is not None:
            cmd.extend(["--profile-dir", str(profile_dir)])
        cmd.extend(["play", str(rom_path)])

        cached_exe_str = metrics.get("cached_native_exe")
        expected_native_exe = Path(cached_exe_str) if isinstance(cached_exe_str, str) else None

        try:
            outcome = effective_live_runner(
                cmd, handoff_duration_s, close_grace_s, expected_native_exe
            )
        except OSError as err:
            failures.append(f"failed to launch `fn64 play` handoff check: {err}")
        else:
            metrics["relaunch_executed"] = True
            metrics["relaunch_returncode"] = outcome.returncode
            metrics["relaunch_forced_terminate"] = outcome.forced_terminate
            metrics["relaunch_early_exit"] = outcome.early_exit
            new_lines, active_log = read_new_log_lines(snap)
            analysis = analyze_live_boot_log(new_lines, stderr_text=outcome.stderr)
            metrics["relaunch_log_path"] = str(active_log)
            metrics["relaunch_new_log_lines"] = analysis.line_count
            metrics["relaunch_rom_launch_seen"] = analysis.rom_launch_seen
            metrics["relaunch_session_exit_seen"] = analysis.session_exit_seen
            metrics["relaunch_native_lane_confirmed"] = analysis.native_lane_confirmed
            metrics["relaunch_detected_lanes"] = analysis.detected_lanes
            metrics["relaunch_error_count"] = len(analysis.error_lines)
            metrics["relaunch_panic_count"] = len(analysis.panic_lines)

            if analysis.line_count == 0:
                failures.append(
                    f"`fn64 play` produced no new fn64.log lines at {active_log}"
                )
            if not analysis.native_lane_confirmed:
                lane_desc = (
                    ", ".join(analysis.detected_lanes) if analysis.detected_lanes else "none"
                )
                failures.append(
                    "`fn64 play` did not hand off to explicit rom_launch lane=Native AOT "
                    f"(rom_launch_seen={analysis.rom_launch_seen}, lanes=[{lane_desc}])"
                )
            if outcome.early_exit:
                failures.append(
                    "`fn64 play` exited prematurely before the handoff run window completed"
                )
            if outcome.forced_terminate:
                failures.append(
                    "`fn64 play` ignored WM_CLOSE and required forced termination"
                )
            if not analysis.session_exit_seen:
                failures.append(
                    "`fn64 play` did not record session_exit in fn64.log"
                )
            if analysis.error_lines:
                failures.append(
                    f"`fn64 play` logged {len(analysis.error_lines)} [ERROR] line(s): "
                    f"{analysis.error_lines[0][:200]}"
                )
            if analysis.panic_lines:
                failures.append(
                    f"`fn64 play` logged {len(analysis.panic_lines)} panic line(s): "
                    f"{analysis.panic_lines[0][:200]}"
                )
            if outcome.returncode not in (0, None) and not outcome.forced_terminate:
                failures.append(
                    f"`fn64 play` exited non-zero: {outcome.returncode}"
                )

            # Re-check failed.json and crashed.json after relaunch.
            post_failed = (
                not metrics["failed_json_present"] and (cache_dir / "failed.json").is_file()
            )
            post_crashed = (
                not metrics["crashed_json_present"] and (cache_dir / "crashed.json").is_file()
            )
            if post_failed or post_crashed:
                post_failures, post_metrics = _inspect_aot_cache_dir(
                    cache_dir,
                    effective_sha,
                    expected_rev=expected_rev,
                )
                metrics.update(post_metrics)
                for item in post_failures:
                    if item not in failures:
                        failures.append(item)

    elapsed_s = time.monotonic() - started
    if failures:
        first_line = failures[0].splitlines()[0]
        return CheckResult(
            check_id="inapp_aot_handoff",
            target=target,
            status=CheckStatus.FAIL,
            summary=first_line if len(failures) == 1 else f"{first_line} (+{len(failures) - 1} more)",
            elapsed_s=elapsed_s,
            metrics=metrics,
            details=failures,
        )

    rec_rev = metrics.get("receipt_engine_revision") or "unknown"
    short_rev = rec_rev[:12] if isinstance(rec_rev, str) else "unknown"
    relaunch_note = (
        "fn64 play -> lane=Native AOT"
        if metrics["relaunch_executed"]
        else "relaunch skipped (--skip-live-boot)"
    )
    return CheckResult(
        check_id="inapp_aot_handoff",
        target=target,
        status=CheckStatus.PASS,
        summary=f"no failed.json, receipt rev={short_rev}, {relaunch_note}",
        elapsed_s=elapsed_s,
        metrics=metrics,
    )


def resolve_rom_list(
    roms: list[str] | None,
    roms_dir: Path | None,
    rom_names: list[str] | None,
) -> list[Path]:
    """Build ordered, deduplicated literal ROM paths without any shell/glob expansion."""
    resolved: list[Path] = []
    seen: set[str] = set()

    if roms_dir is not None and not rom_names:
        raise ValueError("--roms-dir requires at least one --rom-name (no globbing allowed)")
    if rom_names and roms_dir is None:
        raise ValueError("--rom-name requires --roms-dir")

    for raw in roms or []:
        path = Path(raw)
        key = str(path)
        if key not in seen:
            seen.add(key)
            resolved.append(path)

    if roms_dir is not None:
        for name in rom_names or []:
            path = roms_dir / name
            key = str(path)
            if key not in seen:
                seen.add(key)
                resolved.append(path)

    return resolved


def parse_expect_titles(
    specs: list[str] | None,
    roms: list[Path],
) -> dict[str, str]:
    """Map literal ROM key -> expected title from repeatable --expect-title flags.

    Accepts either `rom=title` (matched against full path, basename, or stem) or
    a bare `title` when exactly one ROM is supplied. Fails loudly on unmatched specs.
    """
    mapping: dict[str, str] = {}
    if not specs:
        return mapping
    if not roms:
        raise ValueError("--expect-title requires at least one --rom or --roms-dir/--rom-name")

    for spec in specs:
        if "=" in spec:
            rom_key, expected = spec.split("=", 1)
            rom_key = rom_key.strip()
            expected = expected.strip()
            if not rom_key or not expected:
                raise ValueError(f"invalid --expect-title {spec!r}; expected rom=title")
            matches = [
                rom
                for rom in roms
                if rom_key in (str(rom), rom.name, rom.stem)
                or rom_key.lower() in (str(rom).lower(), rom.name.lower(), rom.stem.lower())
            ]
            if not matches:
                known = ", ".join(r.name for r in roms)
                raise ValueError(
                    f"--expect-title key {rom_key!r} did not match any configured ROM ({known})"
                )
            for match in matches:
                mapping[str(match)] = expected
        else:
            expected = spec.strip()
            if not expected:
                raise ValueError("empty --expect-title value")
            if len(roms) != 1:
                raise ValueError(
                    f"ambiguous --expect-title {spec!r} with {len(roms)} ROMs; use rom=title"
                )
            mapping[str(roms[0])] = expected
    return mapping


def format_human_report(report: GateReport) -> str:
    """Render a crisp ASCII summary table for terminal and CI logs."""
    rows = [
        (
            check.status.value,
            check.check_id,
            check.target or "-",
            f"{check.elapsed_s:.2f}s",
            check.summary,
        )
        for check in report.checks
    ]
    headers = ("STATUS", "CHECK", "TARGET", "TIME", "SUMMARY")
    widths = [len(h) for h in headers]
    for row in rows:
        for idx in range(4):
            widths[idx] = max(widths[idx], len(row[idx]))

    def fmt_row(cols: tuple[str, str, str, str, str]) -> str:
        return (
            f"{cols[0]:<{widths[0]}}  "
            f"{cols[1]:<{widths[1]}}  "
            f"{cols[2]:<{widths[2]}}  "
            f"{cols[3]:>{widths[3]}}  "
            f"{cols[4]}"
        )

    lines = [
        f"fn64 Windows Pre-Playtest Gate ({report.overall.value})",
        f"Executable   : {report.exe}",
    ]
    if report.expected_rev:
        lines.append(f"Expected rev : {report.expected_rev}")
    lines.append("")
    header_line = fmt_row(headers)
    lines.append(header_line)
    lines.append("-" * len(header_line))
    for row in rows:
        lines.append(fmt_row(row))

    failed_checks = [c for c in report.checks if c.status == CheckStatus.FAIL]
    if failed_checks:
        lines.append("")
        lines.append("Failure details:")
        for check in failed_checks:
            label = f"{check.check_id} ({check.target})" if check.target else check.check_id
            lines.append(f"  - {label}:")
            for detail in check.details or [check.summary]:
                lines.append(f"      {detail}")

    counts = report.counts
    lines.append("")
    lines.append(
        f"Summary: {counts['pass']} passed, {counts['fail']} failed, "
        f"{counts['skip']} skipped ({report.elapsed_s:.2f}s total) -> {report.overall.value}"
    )
    return "\n".join(lines)


def build_arg_parser(
    *,
    env: dict[str, str] | None = None,
    platform: str | None = None,
    home: Path | None = None,
) -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="scripts/windows-preplaytest-gate.py",
        description="Automated Windows Pre-Playtest Gate for fn64.",
    )
    parser.add_argument(
        "--exe",
        type=Path,
        default=default_exe_path(env, platform=platform, home=home),
        help="Path to fn64.exe (default: OS install location).",
    )
    parser.add_argument(
        "--expected-rev",
        default=None,
        help="Expected git revision (7+ char prefix or full SHA) for doctor check.",
    )
    parser.add_argument(
        "--rom",
        action="append",
        default=[],
        help="Literal path to a ROM to compile and live-boot (repeatable; never globbed).",
    )
    parser.add_argument(
        "--roms-dir",
        type=Path,
        default=None,
        help="Directory paired with --rom-name entries (literal join, never globbed).",
    )
    parser.add_argument(
        "--rom-name",
        action="append",
        default=[],
        help="Literal ROM filename inside --roms-dir (repeatable; safe for [!] brackets).",
    )
    parser.add_argument(
        "--expect-title",
        action="append",
        default=[],
        help="Expected curated title: rom=title (repeatable) or bare title with one ROM.",
    )
    parser.add_argument(
        "--min-native-pct",
        type=float,
        default=DEFAULT_MIN_NATIVE_PCT,
        help=f"Minimum Native AOT coverage percent (default: {DEFAULT_MIN_NATIVE_PCT}).",
    )
    parser.add_argument(
        "--max-p95-ms",
        type=float,
        default=DEFAULT_MAX_P95_MS,
        help=f"Maximum allowed p95 frame time in ms (default: {DEFAULT_MAX_P95_MS}).",
    )
    parser.add_argument(
        "--duration-s",
        type=float,
        default=DEFAULT_DURATION_S,
        help=f"Live-GPU boot duration in seconds before WM_CLOSE (default: {DEFAULT_DURATION_S}).",
    )
    parser.add_argument(
        "--handoff-duration-s",
        type=float,
        default=DEFAULT_HANDOFF_DURATION_S,
        help=(
            "Duration in seconds for Check 4b `fn64.exe play <rom>` relaunch "
            f"(default: {DEFAULT_HANDOFF_DURATION_S})."
        ),
    )
    parser.add_argument(
        "--close-grace-s",
        type=float,
        default=DEFAULT_CLOSE_GRACE_S,
        help=f"Grace seconds after WM_CLOSE before forced terminate (default: {DEFAULT_CLOSE_GRACE_S}).",
    )
    parser.add_argument(
        "--compile-timeout-s",
        type=float,
        default=DEFAULT_COMPILE_TIMEOUT_S,
        help=f"Timeout in seconds per recompile check (default: {DEFAULT_COMPILE_TIMEOUT_S}).",
    )
    parser.add_argument(
        "--doctor-timeout-s",
        type=float,
        default=DEFAULT_DOCTOR_TIMEOUT_S,
        help=f"Timeout in seconds for doctor check (default: {DEFAULT_DOCTOR_TIMEOUT_S}).",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=None,
        help="Optional --jobs worker count passed to fn64.exe recompile.",
    )
    parser.add_argument(
        "--profile-dir",
        type=Path,
        default=None,
        help="Optional isolated --profile-dir forwarded to fn64.exe.",
    )
    parser.add_argument(
        "--data-dir",
        type=Path,
        default=None,
        help="Override fn64 data directory used to locate fn64.log and manifests.",
    )
    parser.add_argument(
        "--log-path",
        type=Path,
        default=None,
        help="Explicit path to fn64.log (overrides default profile/data dir lookup).",
    )
    parser.add_argument(
        "--recompile-out",
        type=Path,
        default=None,
        help="Optional --out directory for recompile instead of --into-app-cache.",
    )
    parser.add_argument(
        "--expected-icon-frames",
        type=int,
        default=DEFAULT_EXPECTED_ICON_FRAMES,
        help=f"Expected canonical PE icon frame count (default: {DEFAULT_EXPECTED_ICON_FRAMES}).",
    )
    parser.add_argument(
        "--strict-portable-pe",
        action="store_true",
        help=(
            "Run full package-windows.py::check_pe(blob) (static CRT + GUI subsystem) "
            "for packaged release zips instead of icon-only PE check for local installs."
        ),
    )
    parser.add_argument(
        "--skip-pe-icon",
        action="store_true",
        help="Skip PE icon resource audit (recorded as SKIP).",
    )
    parser.add_argument(
        "--skip-compile",
        action="store_true",
        help="Skip cold Native AOT recompile gate (recorded as SKIP).",
    )
    parser.add_argument(
        "--skip-live-boot",
        action="store_true",
        help="Skip live-GPU boot & fn64.log gate (recorded as SKIP, for headless CI).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print machine-readable JSON report to stdout.",
    )
    parser.add_argument(
        "--report-out",
        type=Path,
        default=None,
        help="Write machine-readable JSON report to PATH.",
    )
    return parser


def run_gate(
    args: argparse.Namespace,
    *,
    command_runner: CommandRunner | None = None,
    live_runner: LiveSessionRunner | None = None,
    package_windows_mod: Any | None = None,
    env: dict[str, str] | None = None,
    platform: str | None = None,
    home: Path | None = None,
) -> GateReport:
    started = time.monotonic()
    roms = resolve_rom_list(args.rom, args.roms_dir, args.rom_name)
    expected_titles = parse_expect_titles(args.expect_title, roms)
    checks: list[CheckResult] = []

    if args.skip_pe_icon:
        checks.append(
            CheckResult(
                check_id="pe_icon",
                target=args.exe.name,
                status=CheckStatus.SKIP,
                summary="Skipped by --skip-pe-icon",
            )
        )
    else:
        checks.append(
            audit_pe_icon(
                args.exe,
                expected_frames=args.expected_icon_frames,
                strict_portable_pe=args.strict_portable_pe,
                package_windows_mod=package_windows_mod,
            )
        )

    doctor_res = run_doctor_check(
        args.exe,
        expected_rev=args.expected_rev,
        profile_dir=args.profile_dir,
        timeout_s=args.doctor_timeout_s,
        runner=command_runner,
    )
    checks.append(doctor_res)
    doctor_installed_rev = doctor_res.metrics.get("installed_revision")
    effective_expected_rev = args.expected_rev or (
        doctor_installed_rev if isinstance(doctor_installed_rev, str) else None
    )

    if not roms:
        checks.append(
            CheckResult(
                check_id="native_compile",
                status=CheckStatus.SKIP,
                summary="No ROMs specified (pass --rom or --roms-dir + --rom-name)",
            )
        )
        checks.append(
            CheckResult(
                check_id="live_boot",
                status=CheckStatus.SKIP,
                summary=(
                    "Skipped by --skip-live-boot"
                    if args.skip_live_boot
                    else "No ROMs specified"
                ),
            )
        )
        checks.append(
            CheckResult(
                check_id="inapp_aot_handoff",
                status=CheckStatus.SKIP,
                summary="No ROMs specified",
            )
        )
    else:
        compile_results: dict[str, CheckResult] = {}
        for rom_path in roms:
            if args.skip_compile:
                res = CheckResult(
                    check_id="native_compile",
                    target=rom_path.name,
                    status=CheckStatus.SKIP,
                    summary="Skipped by --skip-compile",
                )
            else:
                res = run_native_compile_check(
                    args.exe,
                    rom_path,
                    min_native_pct=args.min_native_pct,
                    profile_dir=args.profile_dir,
                    recompile_out=args.recompile_out,
                    jobs=args.jobs,
                    timeout_s=args.compile_timeout_s,
                    runner=command_runner,
                )
            compile_results[str(rom_path)] = res
            checks.append(res)

        for rom_path in roms:
            comp = compile_results[str(rom_path)]
            raw_out = comp.metrics.get("output_path")
            expected_native_exe = Path(raw_out) if isinstance(raw_out, str) and raw_out else None
            rom_sha = comp.metrics.get("sha256")
            rom_sha_str = rom_sha if isinstance(rom_sha, str) else None

            if args.skip_live_boot:
                checks.append(
                    CheckResult(
                        check_id="live_boot",
                        target=rom_path.name,
                        status=CheckStatus.SKIP,
                        summary="Skipped by --skip-live-boot",
                    )
                )
            elif comp.status == CheckStatus.FAIL:
                checks.append(
                    CheckResult(
                        check_id="live_boot",
                        target=rom_path.name,
                        status=CheckStatus.SKIP,
                        summary="Skipped because native_compile failed for this ROM",
                    )
                )
            else:
                checks.append(
                    run_live_boot_check(
                        args.exe,
                        rom_path,
                        duration_s=args.duration_s,
                        close_grace_s=args.close_grace_s,
                        max_p95_ms=args.max_p95_ms,
                        expect_title=expected_titles.get(str(rom_path)),
                        expected_native_exe=expected_native_exe,
                        rom_sha256=rom_sha_str,
                        profile_dir=args.profile_dir,
                        data_dir=args.data_dir,
                        log_path=args.log_path,
                        live_runner=live_runner,
                        env=env,
                        platform=platform,
                        home=home,
                    )
                )

            if args.recompile_out is not None:
                checks.append(
                    CheckResult(
                        check_id="inapp_aot_handoff",
                        target=rom_path.name,
                        status=CheckStatus.SKIP,
                        summary="Skipped because --recompile-out bypassed app aot-cache",
                    )
                )
            elif comp.status == CheckStatus.FAIL:
                checks.append(
                    CheckResult(
                        check_id="inapp_aot_handoff",
                        target=rom_path.name,
                        status=CheckStatus.SKIP,
                        summary="Skipped because native_compile failed for this ROM",
                    )
                )
            else:
                checks.append(
                    run_inapp_aot_handoff_check(
                        args.exe,
                        rom_path,
                        expected_rev=effective_expected_rev,
                        rom_sha256=rom_sha_str,
                        handoff_duration_s=args.handoff_duration_s,
                        close_grace_s=args.close_grace_s,
                        skip_relaunch=args.skip_live_boot,
                        profile_dir=args.profile_dir,
                        data_dir=args.data_dir,
                        log_path=args.log_path,
                        live_runner=live_runner,
                        env=env,
                        platform=platform,
                        home=home,
                    )
                )

    return GateReport(
        exe=str(args.exe),
        expected_rev=args.expected_rev,
        checks=checks,
        elapsed_s=time.monotonic() - started,
    )


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    if args.jobs is not None and args.jobs <= 0:
        parser.error("--jobs must be a positive integer")
    if args.expected_icon_frames <= 0:
        parser.error("--expected-icon-frames must be a positive integer")
    if args.min_native_pct < 0.0 or args.min_native_pct > 100.0:
        parser.error("--min-native-pct must be between 0 and 100")
    if args.max_p95_ms <= 0.0:
        parser.error("--max-p95-ms must be positive")
    if args.duration_s < 0.0:
        parser.error("--duration-s must be non-negative")
    if args.handoff_duration_s < 0.0:
        parser.error("--handoff-duration-s must be non-negative")

    try:
        report = run_gate(args)
    except ValueError as err:
        print(f"windows-preplaytest-gate: {err}", file=sys.stderr)
        return 2

    payload = json.dumps(report.to_dict(), indent=2) + "\n"
    if args.report_out is not None:
        args.report_out.parent.mkdir(parents=True, exist_ok=True)
        args.report_out.write_text(payload, encoding="ascii")

    if args.json:
        sys.stdout.write(payload)
    else:
        print(format_human_report(report))

    return 0 if report.overall == CheckStatus.PASS else 1


if __name__ == "__main__":
    sys.exit(main())
