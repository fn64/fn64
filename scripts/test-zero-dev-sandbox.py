#!/usr/bin/env python3
"""Automated clean-PATH "Zero Dev Tools" sandbox verification for fn64.

Verifies empirically against a real built `fn64` binary under a strictly
stripped OS-only PATH and isolated profile/home/data directories that:
  1. `fn64 --version` and `fn64 doctor --json` succeed cleanly with zero
     developer tools visible (`rustc`, `rustup`, `cargo`, `cc`, MSVC, etc.).
  2. Zero startup/probe network connections are attempted (enforced via a live
     loopback TCP proxy trap pointed to by HTTP_PROXY/HTTPS_PROXY/ALL_PROXY).
  3. `NativeSetupPlan` in `doctor --json` accurately classifies missing layers
     (`needs_setup`, plus `macos_apple_clt` when Apple CLT is absent via
     `DEVELOPER_DIR` simulation on macOS or in a virgin VM) without panicking.
  4. Clean-room synthetic ELF-boot ROM inspection (`inspect --json`) and
     headless Instant Play (`--no-native --trial-start`) run cleanly with zero
     dev tools and zero private ROMs.

Usage:
  python3 scripts/test-zero-dev-sandbox.py --self-test
  python3 scripts/test-zero-dev-sandbox.py [--fn64 PATH] [--virgin-vm] [--json]
  python3 scripts/test-zero-dev-sandbox.py --run-all [--fn64 PATH]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import unittest
from typing import Any, Mapping

REPO_ROOT = Path(__file__).resolve().parent.parent

UNIX_BARE_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
WINDOWS_BARE_PATH_DEFAULT = r"C:\Windows\System32;C:\Windows"

# Developer toolchain, compiler, SDK, and override environment variables that
# MUST be absent in the zero-dev-tool sandbox.
SCRUBBED_DEV_ENV_VARS: tuple[str, ...] = (
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "CARGO_HOME",
    "CARGO",
    "RUSTC",
    "RUSTDOC",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_TARGET_DIR",
    "CC",
    "CXX",
    "AR",
    "LD",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "VCINSTALLDIR",
    "VSINSTALLDIR",
    "VCToolsInstallDir",
    "VCToolsVersion",
    "WindowsSdkDir",
    "WindowsSDKVersion",
    "UniversalCRTSdkDir",
    "DEVELOPER_DIR",
    "SDKROOT",
    "INCLUDE",
    "LIB",
    "LIBPATH",
    "CL",
    "_CL_",
    "CCC_OVERRIDE_OPTIONS",
    "FN64_AOT_ALLOW_NETWORK",
    "FN64_SHARD_BACKEND",
    "FN64_RECOMPILE_JOBS",
    "FN64_AOT_CACHE_REVISION",
    "FN64_BUILD_SHA",
    "FN64_OFFLINE",
    "NO_PROXY",
    "no_proxy",
)

UNIX_MINIMAL_OS_VARS: tuple[str, ...] = (
    "LANG",
    "LC_ALL",
    "TERM",
    "USER",
    "LOGNAME",
)

WINDOWS_MINIMAL_OS_VARS: tuple[str, ...] = (
    "SystemRoot",
    "SystemDrive",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
)

PANIC_MARKERS: tuple[str, ...] = (
    "panicked at",
    "RUST_BACKTRACE",
    "thread 'main' panicked",
    "stack backtrace:",
)

PROXY_ENV_KEYS: tuple[str, ...] = (
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
)

MACOS_SANDBOX_EXEC = "/usr/bin/sandbox-exec"
MACOS_SEATBELT_DENY_REMOTE_IP = "(version 1)(allow default)(deny network-outbound (remote ip))"

NETWORK_ISOLATION_MACOS_SEATBELT = "macos_seatbelt_deny_remote_ip"
NETWORK_ISOLATION_LINUX_UNSHARE = "linux_unshare_netns"
NETWORK_ISOLATION_PROXY_AND_ENV = "proxy_trap_and_dns_scrub_plus_offline_env"


def resolve_network_isolation(platform_name: str | None = None) -> tuple[str, list[str]]:
    """Select the strongest available OS-level outbound-IP denial wrapper.

    Returns `(mode_name, command_prefix)`:
    - macOS: `/usr/bin/sandbox-exec` with Seatbelt `deny network-outbound (remote ip)`
      so even direct TCP sockets bypassing `HTTP_PROXY` (e.g. `fn64-net`) are
      rejected by the kernel while local Mach/Unix IPC keeps working.
    - Linux: `unshare -rn` (isolated network namespace with no external routes)
      when unprivileged user/net namespaces are permitted.
    - Fallback / Windows: honest `proxy_trap_and_dns_scrub_plus_offline_env`
      (no wrapper prefix; loopback proxy trap + scrubbed env vars only).
    """
    plat = normalize_platform(platform_name)
    if plat == "darwin" and Path(MACOS_SANDBOX_EXEC).is_file():
        return (
            NETWORK_ISOLATION_MACOS_SEATBELT,
            [MACOS_SANDBOX_EXEC, "-p", MACOS_SEATBELT_DENY_REMOTE_IP],
        )
    if plat == "linux":
        unshare = shutil.which("unshare") or (
            "/usr/bin/unshare" if Path("/usr/bin/unshare").is_file() else None
        )
        if unshare:
            probe = subprocess.run(
                [unshare, "-rn", "true"],
                capture_output=True,
                text=True,
                timeout=5,
                check=False,
            )
            if probe.returncode == 0:
                return (NETWORK_ISOLATION_LINUX_UNSHARE, [unshare, "-rn"])
    return (NETWORK_ISOLATION_PROXY_AND_ENV, [])


def verify_direct_tcp_blocked(
    isolation_mode: str,
    cmd_prefix: list[str],
    *,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Negative control proving a direct TCP socket bypassing HTTP_PROXY is blocked.

    Opens a separate local loopback TCP listener (not the HTTP proxy trap),
    runs a child Python process under `cmd_prefix` attempting
    `socket.create_connection(("127.0.0.1", port))`, and asserts the kernel
    rejects it with zero connections accepted on the listener.
    """
    if not cmd_prefix:
        return {
            "enforced": False,
            "mode": isolation_mode,
            "blocked": False,
            "canary_connections": 0,
        }

    with LocalProxyTrap() as direct_canary:
        probe_code = (
            "import socket, sys; "
            f"s = socket.create_connection(('127.0.0.1', {direct_canary.port}), timeout=1.5); "
            "s.close(); "
            "sys.exit(0)"
        )
        proc = subprocess.run(
            [*cmd_prefix, sys.executable, "-c", probe_code],
            env=dict(env) if env is not None else None,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        hits = direct_canary.connection_count()
        blocked = proc.returncode != 0 and hits == 0
        if not blocked:
            raise AssertionError(
                f"direct-TCP negative control FAILED under {isolation_mode}: "
                f"child exited {proc.returncode} with {hits} direct listener hit(s) "
                f"(stderr={proc.stderr.strip()!r})"
            )
        err_tail = proc.stderr.strip().splitlines()[-1] if proc.stderr.strip() else ""
        return {
            "enforced": True,
            "mode": isolation_mode,
            "blocked": True,
            "canary_connections": hits,
            "child_returncode": proc.returncode,
            "child_error": err_tail,
        }


def normalize_platform(platform_name: str | None = None) -> str:
    raw = (platform_name or sys.platform).lower()
    if raw.startswith("darwin") or raw == "macos":
        return "darwin"
    if raw.startswith("win"):
        return "win32"
    return "linux"


def build_stripped_env(
    sandbox_root: Path,
    *,
    platform_name: str | None = None,
    proxy_url: str | None = None,
    base_env: Mapping[str, str] | None = None,
    extra_env: Mapping[str, str] | None = None,
) -> dict[str, str]:
    """Construct a clean-machine environment with zero visible dev tools."""
    plat = normalize_platform(platform_name)
    source_env = os.environ if base_env is None else base_env
    home_dir = sandbox_root / "home"
    data_dir = sandbox_root / "data"
    config_dir = sandbox_root / "config"
    cache_dir = sandbox_root / "cache"
    tmp_dir = sandbox_root / "tmp"
    for directory in (home_dir, data_dir, config_dir, cache_dir, tmp_dir):
        directory.mkdir(parents=True, exist_ok=True)

    env: dict[str, str] = {}
    if plat == "win32":
        for key in WINDOWS_MINIMAL_OS_VARS:
            if key in source_env and source_env[key]:
                env[key] = source_env[key]
        sys_root = env.get("SystemRoot", r"C:\Windows").rstrip("\\/")
        env["SystemRoot"] = sys_root
        env["WINDIR"] = env.get("WINDIR", sys_root)
        env["PATH"] = f"{sys_root}\\System32;{sys_root}"
        env["USERPROFILE"] = str(home_dir)
        env["APPDATA"] = str(config_dir)
        env["LOCALAPPDATA"] = str(data_dir)
        env["TEMP"] = str(tmp_dir)
        env["TMP"] = str(tmp_dir)
        drive, tail = os.path.splitdrive(str(home_dir))
        if drive:
            env["HOMEDRIVE"] = drive
            env["HOMEPATH"] = tail or "\\"
    else:
        for key in UNIX_MINIMAL_OS_VARS:
            if key in source_env and source_env[key]:
                env[key] = source_env[key]
        env["PATH"] = UNIX_BARE_PATH
        env["HOME"] = str(home_dir)
        env["TMPDIR"] = str(tmp_dir)
        env["XDG_CONFIG_HOME"] = str(config_dir)
        env["XDG_DATA_HOME"] = str(data_dir)
        env["XDG_CACHE_HOME"] = str(cache_dir)

    env["FN64_DATA_DIR"] = str(data_dir)

    # Guarantee none of the scrubbed developer vars leaked in from minimal OS vars.
    for key in SCRUBBED_DEV_ENV_VARS:
        env.pop(key, None)

    if proxy_url:
        for key in PROXY_ENV_KEYS:
            env[key] = proxy_url

    if extra_env:
        for key, value in extra_env.items():
            env[key] = value

    return env


class LocalProxyTrap:
    """Loopback TCP trap server that records every unexpected network attempt."""

    def __init__(self, host: str = "127.0.0.1") -> None:
        self._host = host
        self._sock: socket.socket | None = None
        self._thread: threading.Thread | None = None
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._connections: list[dict[str, str]] = []
        self.port: int = 0

    @property
    def url(self) -> str:
        return f"http://{self._host}:{self.port}"

    def start(self) -> "LocalProxyTrap":
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind((self._host, 0))
        sock.listen(16)
        sock.settimeout(0.05)
        self._sock = sock
        self.port = sock.getsockname()[1]
        self._stop.clear()
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()
        return self

    def _serve(self) -> None:
        assert self._sock is not None
        while not self._stop.is_set():
            try:
                conn, peer = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                conn.settimeout(0.25)
                try:
                    raw = conn.recv(512)
                except OSError:
                    raw = b""
                first_line = raw.splitlines()[0].decode("utf-8", "replace") if raw else ""
                with self._lock:
                    self._connections.append(
                        {"peer": f"{peer[0]}:{peer[1]}", "request": first_line}
                    )
                try:
                    conn.sendall(
                        b"HTTP/1.1 503 Service Unavailable\r\n"
                        b"Content-Length: 0\r\n"
                        b"Connection: close\r\n\r\n"
                    )
                except OSError:
                    pass

    def connections(self) -> list[dict[str, str]]:
        with self._lock:
            return list(self._connections)

    def connection_count(self) -> int:
        with self._lock:
            return len(self._connections)

    def assert_zero_connections(self, phase: str) -> None:
        seen = self.connections()
        if seen:
            raise AssertionError(
                f"{phase}: expected 0 network attempts, observed {len(seen)}: {seen}"
            )

    def stop(self) -> None:
        self._stop.set()
        if self._sock is not None:
            try:
                self._sock.close()
            except OSError:
                pass
            self._sock = None
        if self._thread is not None:
            self._thread.join(timeout=2.0)
            self._thread = None

    def __enter__(self) -> "LocalProxyTrap":
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()


# -- Clean-Room Synthetic ELF-Boot N64 ROM Fixture ---------------------------

def _mips_i(op: int, rs: int, rt: int, imm: int) -> int:
    return ((op & 0x3F) << 26) | ((rs & 0x1F) << 21) | ((rt & 0x1F) << 16) | (imm & 0xFFFF)


def _mips_li(rt: int, value: int) -> list[int]:
    return [
        _mips_i(15, 0, rt, (value >> 16) & 0xFFFF),  # lui rt, hi
        _mips_i(13, rt, rt, value & 0xFFFF),         # ori rt, rt, lo
    ]


def _mips_addiu(rt: int, rs: int, imm: int) -> int:
    return _mips_i(9, rs, rt, imm)


def _mips_sw(rt: int, offset: int, rs: int) -> int:
    return _mips_i(43, rs, rt, offset)


def _mips_bne(rs: int, rt: int, offset_words: int) -> int:
    return _mips_i(5, rs, rt, offset_words)


def build_synthetic_elf_rom() -> bytes:
    """Build a 16 KiB clean-room synthetic N64 ELF-boot .z64 ROM.

    Contains zero retail bytes: an unrecognized (zeroed) IPL3 region plus a
    big-endian MIPS ELF32 executable at 0x1900 that paints a 320x240 RGBA5551
    framebuffer with a contrasting center pixel, configures NTSC VI scanout
    with VI_INTR at half-line 2, and acknowledges VI interrupts in a loop.
    """
    entry = 0x8000_0400
    elf_at = 0x1900
    code_file_off = 0x400
    framebuffer = 0xA020_0000
    pixels = 320 * 240
    red = 0xF801
    white = 0xFFFF
    t0, t1, t2 = 8, 9, 10

    words: list[int] = []

    def store(addr: int, val: int) -> None:
        words.extend(_mips_li(t0, addr))
        words.extend(_mips_li(t1, val))
        words.append(_mips_sw(t1, 0, t0))

    # Fill 320x240 RGBA5551 framebuffer with red, then place one contrasting pixel
    # at the center so headless trial-start verifies non-flat picture rendering.
    two_red = (red << 16) | red
    words.extend(_mips_li(t0, framebuffer))
    words.extend(_mips_li(t1, two_red))
    words.extend(_mips_li(t2, framebuffer + pixels * 2))
    words.extend([
        _mips_addiu(t0, t0, 4),
        _mips_bne(t0, t2, -2),
        _mips_sw(t1, -4, t0),
    ])
    center_addr = framebuffer + (120 * 320 + 160) * 2
    store(center_addr, (white << 16) | red)

    # 320x240 16-bit NTSC VI scanout, interrupt on half-line 2.
    for reg, val in (
        (0x04, framebuffer & 0x1FFF_FFFF),
        (0x08, 320),
        (0x0C, 2),
        (0x14, 0x03E5_2239),
        (0x18, 0x020D),
        (0x1C, 0x0C15),
        (0x20, 0x0C15_0C15),
        (0x24, 0x006C_02EC),
        (0x28, 0x0025_01FF),
        (0x2C, 0x000E_0204),
        (0x30, 0x0200),
        (0x34, 0x0400),
        (0x00, 0x3202),
    ):
        store(0xA440_0000 + reg, val)

    # Acknowledge VI_CURRENT interrupt forever.
    words.extend(_mips_li(t0, 0xA440_0010))
    words.extend([
        _mips_sw(0, 0, t0),
        _mips_bne(t0, 0, -2),
        0,  # nop in branch delay slot
    ])

    code_bytes = b"".join(struct.pack(">I", w) for w in words)
    rom = bytearray(0x4000)
    rom[0:4] = bytes([0x80, 0x37, 0x12, 0x40])
    struct.pack_into(">I", rom, 0x08, entry)
    rom[0x20:0x34] = b"SYNTHETIC SANDBOX   "
    rom[0x3E] = ord("E")  # NTSC destination code (neutral synthetic header)

    # Big-endian ELF32 header (ET_EXEC=2, EM_MIPS=8) with 1 PT_LOAD segment.
    elf = memoryview(rom)[elf_at:]
    elf[0:6] = bytes([0x7F, ord("E"), ord("L"), ord("F"), 1, 2])
    struct.pack_into(">HH", elf, 0x10, 2, 8)
    struct.pack_into(">II", elf, 0x18, entry, 0x34)
    struct.pack_into(">HH", elf, 0x2A, 0x20, 1)
    # Program header at +0x34: PT_LOAD=1, p_flags=PF_X|PF_R (5)
    struct.pack_into(
        ">IIIIIIII",
        elf,
        0x34,
        1,               # p_type = PT_LOAD
        code_file_off,   # p_offset
        entry,           # p_vaddr
        0,               # p_paddr
        len(code_bytes), # p_filesz
        len(code_bytes), # p_memsz
        5,               # p_flags = PF_X | PF_R
        4,               # p_align
    )
    elf[code_file_off : code_file_off + len(code_bytes)] = code_bytes
    return bytes(rom)


# -- Output Validators -------------------------------------------------------

def assert_no_panic_markers(text: str, label: str) -> None:
    for marker in PANIC_MARKERS:
        if marker in text:
            raise AssertionError(f"{label}: unexpected panic marker {marker!r} in output:\n{text}")


def validate_version_output(stdout: str, stderr: str) -> str:
    assert_no_panic_markers(stdout + "\n" + stderr, "fn64 --version")
    line = stdout.strip().splitlines()[0].strip() if stdout.strip() else ""
    if not re.match(r"^fn64\s+\d+\.\d+\.\d+", line):
        raise AssertionError(f"fn64 --version: unexpected output {stdout!r}")
    return line


def validate_doctor_json(
    report: dict[str, Any],
    *,
    platform_name: str,
    expect_missing_clt: bool = False,
    expect_virgin_no_linker: bool = False,
) -> dict[str, Any]:
    plat = normalize_platform(platform_name)
    if report.get("relay") != "skipped":
        raise AssertionError(f"doctor --json: expected relay='skipped', got {report.get('relay')!r}")
    if report.get("rustc") is not None:
        raise AssertionError(
            f"doctor --json: ambient rustc leaked into zero-dev sandbox: {report.get('rustc')!r}"
        )

    plan = report.get("native_setup_plan")
    if not isinstance(plan, dict):
        raise AssertionError(
            f"doctor --json: missing native_setup_plan object (got {type(plan).__name__})"
        )
    if plan.get("schema") != "fn64.native-setup-plan.v1":
        raise AssertionError(f"doctor --json: unexpected setup plan schema {plan.get('schema')!r}")
    if not plan.get("pinned_rustc_version"):
        raise AssertionError("doctor --json: missing pinned_rustc_version")

    detected = plan.get("detected_tools")
    if not isinstance(detected, dict):
        raise AssertionError("doctor --json: missing detected_tools object")
    if detected.get("rustc") is not None:
        raise AssertionError(
            f"doctor --json: expected detected_tools.rustc=None in zero-dev sandbox, got {detected['rustc']!r}"
        )
    if detected.get("rustup") is not None:
        raise AssertionError(
            f"doctor --json: expected detected_tools.rustup=None in zero-dev sandbox, got {detected['rustup']!r}"
        )
    if detected.get("layer1_engine") is not None:
        raise AssertionError(
            f"doctor --json: expected detected_tools.layer1_engine=None in isolated profile, got {detected['layer1_engine']!r}"
        )

    status = plan.get("status")
    if status != "needs_setup":
        raise AssertionError(
            f"doctor --json: expected status='needs_setup' when Layer 1 and Layer 2 are absent, got {status!r}"
        )

    missing_layers = plan.get("missing_layers")
    if not isinstance(missing_layers, list) or not missing_layers:
        raise AssertionError("doctor --json: missing_layers must be a non-empty list")
    missing_ids = [layer.get("id") for layer in missing_layers if isinstance(layer, dict)]
    for required_layer in ("layer1_engine", "layer2_toolchain"):
        if required_layer not in missing_ids:
            raise AssertionError(
                f"doctor --json: expected {required_layer!r} in missing_layers, got {missing_ids!r}"
            )

    remediation = plan.get("remediation_steps")
    if not isinstance(remediation, list) or not remediation:
        raise AssertionError("doctor --json: remediation_steps must be non-empty")

    if expect_missing_clt:
        if detected.get("linker") is not None:
            raise AssertionError(
                f"doctor --json (missing CLT): expected linker=None, got {detected['linker']!r}"
            )
        if "macos_apple_clt" not in missing_ids:
            raise AssertionError(
                f"doctor --json (missing CLT): expected 'macos_apple_clt' in missing_layers, got {missing_ids!r}"
            )
        commands = [step.get("command") or "" for step in remediation if isinstance(step, dict)]
        if not any("xcode-select --install" in cmd for cmd in commands):
            raise AssertionError(
                f"doctor --json (missing CLT): expected 'xcode-select --install' remediation, got {commands!r}"
            )

    if expect_virgin_no_linker:
        if detected.get("linker") is not None:
            raise AssertionError(
                f"doctor --json (virgin VM): expected linker=None, got {detected['linker']!r}"
            )
        expected_linker_layer = {
            "darwin": "macos_apple_clt",
            "win32": "windows_gnullvm_stubs",
            "linux": "linux_linker",
        }[plat]
        if expected_linker_layer not in missing_ids:
            raise AssertionError(
                f"doctor --json (virgin VM): expected {expected_linker_layer!r} in missing_layers, got {missing_ids!r}"
            )
        if plat == "win32" and plan.get("abi_lane") != "windows-gnullvm":
            raise AssertionError(
                f"doctor --json (virgin Windows VM): expected abi_lane='windows-gnullvm', got {plan.get('abi_lane')!r}"
            )

    return {
        "status": status,
        "target_triple": plan.get("target_triple"),
        "abi_lane": plan.get("abi_lane"),
        "linker_detected": detected.get("linker") is not None,
        "missing_layers": missing_ids,
        "total_download_bytes": plan.get("total_download_bytes"),
    }


def validate_inspect_json(report: dict[str, Any], expected_sha256: str) -> dict[str, Any]:
    if report.get("sha256") != expected_sha256:
        raise AssertionError(
            f"inspect --json: sha256 mismatch (expected {expected_sha256}, got {report.get('sha256')!r})"
        )
    if report.get("boot_ready") is not True:
        raise AssertionError(f"inspect --json: expected boot_ready=true, got {report.get('boot_ready')!r}")
    if report.get("engine_available") is not False:
        raise AssertionError(
            f"inspect --json: expected engine_available=false in clean sandbox, got {report.get('engine_available')!r}"
        )
    if report.get("recompile_ready") is not False:
        raise AssertionError(
            f"inspect --json: expected recompile_ready=false in clean sandbox, got {report.get('recompile_ready')!r}"
        )
    return {
        "sha256": report["sha256"],
        "boot_ready": report["boot_ready"],
        "engine_available": report["engine_available"],
        "cached_aot": report.get("cached_aot"),
    }


def validate_trial_start_output(stdout: str, stderr: str) -> dict[str, Any]:
    assert_no_panic_markers(stdout + "\n" + stderr, "fn64 --trial-start")
    reports: list[dict[str, Any]] = []
    for line in stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(obj, dict) and obj.get("schema") == "fn64.trial-start.v1":
            reports.append(obj)
    if not reports:
        raise AssertionError(
            f"fn64 --trial-start: emitted zero fn64.trial-start.v1 progress lines.\nstdout:\n{stdout}\nstderr:\n{stderr}"
        )
    last = reports[-1]
    fields = int(last.get("fields", 0))
    compiled = int(last.get("compiled", -1))
    flat = bool(last.get("flat", True))
    if fields < 600:
        raise AssertionError(f"fn64 --trial-start: expected fields>=600, got {fields}")
    if compiled != 0:
        raise AssertionError(
            f"fn64 --trial-start: expected compiled=0 (dynamic Instant Play), got {compiled}"
        )
    if flat:
        raise AssertionError(
            "fn64 --trial-start: expected flat=false (non-flat synthetic framebuffer)"
        )
    return {
        "progress_reports": len(reports),
        "final_fields": fields,
        "compiled_entries": compiled,
        "flat": flat,
    }


# -- Live Sandbox Runner -----------------------------------------------------

def discover_fn64_binary(explicit: str | None) -> Path:
    if explicit:
        path = Path(explicit).expanduser().resolve()
        if not path.is_file():
            raise FileNotFoundError(f"fn64 binary not found at {path}")
        return path
    exe = "fn64.exe" if normalize_platform() == "win32" else "fn64"
    candidates = [
        REPO_ROOT / "target" / "release" / exe,
        REPO_ROOT / "target" / "debug" / exe,
        REPO_ROOT / "target" / "x86_64-pc-windows-msvc" / "release" / exe,
        REPO_ROOT / "target" / "x86_64-pc-windows-msvc" / "debug" / exe,
    ]
    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()
    searched = ", ".join(str(c) for c in candidates)
    raise FileNotFoundError(
        f"no built fn64 binary found (checked {searched}); pass --fn64 <PATH> or build fn64-shell first"
    )


def _run_sandbox_cmd(
    cmd: list[str],
    *,
    env: dict[str, str],
    cwd: Path,
    timeout_secs: int,
    label: str,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        cmd,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout_secs,
        check=False,
    )
    assert_no_panic_markers(proc.stdout + "\n" + proc.stderr, label)
    if proc.returncode != 0:
        raise AssertionError(
            f"{label}: exited with code {proc.returncode}\n"
            f"cmd: {cmd}\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
    return proc


def run_live_sandbox(
    fn64_bin: Path,
    *,
    virgin_vm: bool = False,
    skip_instant_play: bool = False,
    timeout_secs: int = 120,
) -> dict[str, Any]:
    plat = normalize_platform()
    isolation_mode, net_prefix = resolve_network_isolation(plat)
    with tempfile.TemporaryDirectory(prefix="fn64-zero-dev-sandbox-") as tmp:
        sandbox_root = Path(tmp)
        profile_dir = sandbox_root / "profile"
        profile_dir.mkdir(parents=True, exist_ok=True)
        work_dir = sandbox_root / "work"
        work_dir.mkdir(parents=True, exist_ok=True)

        with LocalProxyTrap() as trap:
            env = build_stripped_env(sandbox_root, platform_name=plat, proxy_url=trap.url)

            # 0. When OS-level direct-IP denial is active, prove a direct TCP
            # socket bypassing HTTP_PROXY is genuinely blocked by the kernel.
            direct_tcp_control = verify_direct_tcp_blocked(
                isolation_mode,
                net_prefix,
                env=env,
            )

            # 1. `fn64 --version`
            ver_proc = _run_sandbox_cmd(
                [*net_prefix, str(fn64_bin), "--version"],
                env=env,
                cwd=work_dir,
                timeout_secs=30,
                label="fn64 --version",
            )
            version_line = validate_version_output(ver_proc.stdout, ver_proc.stderr)
            trap.assert_zero_connections("fn64 --version")

            # 2. `fn64 --profile-dir <profile> doctor --json`
            doc_proc = _run_sandbox_cmd(
                [
                    *net_prefix,
                    str(fn64_bin),
                    "--profile-dir",
                    str(profile_dir),
                    "doctor",
                    "--json",
                ],
                env=env,
                cwd=work_dir,
                timeout_secs=30,
                label="fn64 doctor --json",
            )
            doctor_json = json.loads(doc_proc.stdout)
            doctor_summary = validate_doctor_json(
                doctor_json,
                platform_name=plat,
                expect_virgin_no_linker=virgin_vm,
            )
            trap.assert_zero_connections("fn64 doctor --json")

            # 3. On macOS, also prove missing Apple CLT classification via nonexistent DEVELOPER_DIR.
            macos_no_clt_summary: dict[str, Any] | None = None
            if plat == "darwin":
                missing_dev_dir = sandbox_root / "missing-developer-dir"
                no_clt_env = build_stripped_env(
                    sandbox_root,
                    platform_name=plat,
                    proxy_url=trap.url,
                    extra_env={"DEVELOPER_DIR": str(missing_dev_dir)},
                )
                clt_proc = _run_sandbox_cmd(
                    [
                        *net_prefix,
                        str(fn64_bin),
                        "--profile-dir",
                        str(profile_dir),
                        "doctor",
                        "--json",
                    ],
                    env=no_clt_env,
                    cwd=work_dir,
                    timeout_secs=30,
                    label="fn64 doctor --json (missing Apple CLT)",
                )
                clt_json = json.loads(clt_proc.stdout)
                macos_no_clt_summary = validate_doctor_json(
                    clt_json,
                    platform_name=plat,
                    expect_missing_clt=True,
                )
                trap.assert_zero_connections("fn64 doctor --json (missing Apple CLT)")

            # 4. Synthetic clean-room ELF-boot ROM inspect + headless Instant Play (`--trial-start`).
            inspect_summary: dict[str, Any] | None = None
            instant_play_summary: dict[str, Any] | None = None
            if not skip_instant_play:
                rom_bytes = build_synthetic_elf_rom()
                rom_sha = hashlib.sha256(rom_bytes).hexdigest()
                rom_path = sandbox_root / "synthetic-sandbox.z64"
                rom_path.write_bytes(rom_bytes)

                ins_proc = _run_sandbox_cmd(
                    [
                        *net_prefix,
                        str(fn64_bin),
                        "--profile-dir",
                        str(profile_dir),
                        "inspect",
                        str(rom_path),
                        "--json",
                    ],
                    env=env,
                    cwd=work_dir,
                    timeout_secs=30,
                    label="fn64 inspect --json",
                )
                inspect_json = json.loads(ins_proc.stdout)
                inspect_summary = validate_inspect_json(inspect_json, rom_sha)
                trap.assert_zero_connections("fn64 inspect --json")

                trial_profile = sandbox_root / "trial-profile"
                trial_profile.mkdir(parents=True, exist_ok=True)
                trial_proc = _run_sandbox_cmd(
                    [
                        *net_prefix,
                        str(fn64_bin),
                        "--profile-dir",
                        str(trial_profile),
                        "--rom",
                        str(rom_path),
                        "--no-native",
                        "--trial-start",
                    ],
                    env=env,
                    cwd=work_dir,
                    timeout_secs=timeout_secs,
                    label="fn64 --no-native --trial-start",
                )
                instant_play_summary = validate_trial_start_output(
                    trial_proc.stdout, trial_proc.stderr
                )
                trap.assert_zero_connections("fn64 --no-native --trial-start")

            return {
                "schema": "fn64.zero-dev-sandbox.v1",
                "platform": plat,
                "binary": str(fn64_bin),
                "stripped_path": env["PATH"],
                "network_isolation": isolation_mode,
                "direct_tcp_negative_control": direct_tcp_control,
                "version": version_line,
                "doctor": doctor_summary,
                "macos_missing_clt_probe": macos_no_clt_summary,
                "synthetic_inspect": inspect_summary,
                "instant_play_trial": instant_play_summary,
                "proxy_trap_connections": trap.connection_count(),
                "passed": True,
            }


# -- Fast Offline Python Unittest Suite --------------------------------------

class ZeroDevSandboxTests(unittest.TestCase):
    def test_unix_stripped_env_scrubs_all_dev_vars_and_isolates_paths(self) -> None:
        poisoned = {
            "PATH": "/opt/homebrew/bin:/Users/dev/.cargo/bin:/usr/bin:/bin",
            "HOME": "/Users/dev",
            "RUSTUP_HOME": "/Users/dev/.rustup",
            "CARGO_HOME": "/Users/dev/.cargo",
            "RUSTC": "/Users/dev/.cargo/bin/rustc",
            "CC": "/usr/bin/clang",
            "CXX": "/usr/bin/clang++",
            "DEVELOPER_DIR": "/Applications/Xcode.app/Contents/Developer",
            "VCINSTALLDIR": r"C:\VS\VC",
            "VSINSTALLDIR": r"C:\VS",
            "INCLUDE": "/some/include",
            "LIB": "/some/lib",
            "FN64_AOT_ALLOW_NETWORK": "1",
            "FN64_SHARD_BACKEND": "c",
            "NO_PROXY": "*",
            "LANG": "en_US.UTF-8",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = build_stripped_env(
                root,
                platform_name="darwin",
                proxy_url="http://127.0.0.1:43210",
                base_env=poisoned,
            )
            self.assertEqual(env["PATH"], UNIX_BARE_PATH)
            self.assertEqual(env["HOME"], str(root / "home"))
            self.assertEqual(env["FN64_DATA_DIR"], str(root / "data"))
            self.assertEqual(env["LANG"], "en_US.UTF-8")
            for key in SCRUBBED_DEV_ENV_VARS:
                self.assertNotIn(key, env, f"dev env var {key} must be scrubbed")
            for key in PROXY_ENV_KEYS:
                self.assertEqual(env[key], "http://127.0.0.1:43210")

    def test_windows_stripped_env_uses_system32_and_scrubs_msvc(self) -> None:
        poisoned = {
            "PATH": r"C:\Users\dev\.cargo\bin;C:\Program Files\LLVM\bin;C:\Windows\System32",
            "SystemRoot": r"C:\Windows",
            "SystemDrive": "C:",
            "VCINSTALLDIR": r"C:\Program Files\Microsoft Visual Studio\2022\VC",
            "VSINSTALLDIR": r"C:\Program Files\Microsoft Visual Studio\2022",
            "VCToolsInstallDir": r"C:\Program Files\Microsoft Visual Studio\2022\VC\Tools",
            "WindowsSdkDir": r"C:\Program Files (x86)\Windows Kits\10",
            "WindowsSDKVersion": "10.0.22621.0\\",
            "INCLUDE": r"C:\Program Files (x86)\Windows Kits\10\Include",
            "LIB": r"C:\Program Files (x86)\Windows Kits\10\Lib",
            "CARGO_HOME": r"C:\Users\dev\.cargo",
            "RUSTUP_HOME": r"C:\Users\dev\.rustup",
            "RUSTC": r"C:\Users\dev\.cargo\bin\rustc.exe",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = build_stripped_env(
                root,
                platform_name="win32",
                proxy_url="http://127.0.0.1:43211",
                base_env=poisoned,
            )
            self.assertEqual(env["PATH"], WINDOWS_BARE_PATH_DEFAULT)
            self.assertEqual(env["USERPROFILE"], str(root / "home"))
            self.assertEqual(env["LOCALAPPDATA"], str(root / "data"))
            self.assertEqual(env["FN64_DATA_DIR"], str(root / "data"))
            for key in SCRUBBED_DEV_ENV_VARS:
                self.assertNotIn(key, env, f"Windows dev env var {key} must be scrubbed")

    def test_proxy_trap_records_real_http_requests_even_with_ambient_no_proxy_star(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with LocalProxyTrap() as trap:
                trap.assert_zero_connections("before request")
                poisoned_parent = dict(os.environ)
                poisoned_parent["NO_PROXY"] = "*"
                poisoned_parent["no_proxy"] = "*"
                child_env = build_stripped_env(
                    root,
                    platform_name=normalize_platform(),
                    proxy_url=trap.url,
                    base_env=poisoned_parent,
                )
                self.assertNotIn("NO_PROXY", child_env)
                self.assertNotIn("no_proxy", child_env)
                probe_code = (
                    "import sys, urllib.error, urllib.request\n"
                    "try:\n"
                    "    urllib.request.urlopen('http://fn64.app/aot/manifest.json', timeout=2)\n"
                    "    sys.exit(2)\n"
                    "except urllib.error.HTTPError as err:\n"
                    "    sys.exit(0 if err.code == 503 else 3)\n"
                )
                proc = subprocess.run(
                    [sys.executable, "-c", probe_code],
                    env=child_env,
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=False,
                )
                self.assertEqual(
                    proc.returncode,
                    0,
                    f"expected HTTP 503 from proxy trap even when parent had NO_PROXY=*; "
                    f"rc={proc.returncode}, stderr={proc.stderr!r}",
                )
                self.assertEqual(trap.connection_count(), 1)
                self.assertIn("fn64.app", trap.connections()[0]["request"])
                with self.assertRaises(AssertionError):
                    trap.assert_zero_connections("after unexpected request")

    def test_os_network_isolation_blocks_direct_tcp_bypassing_http_proxy(self) -> None:
        plat = normalize_platform()
        mode, prefix = resolve_network_isolation(plat)
        if plat == "darwin":
            self.assertEqual(mode, NETWORK_ISOLATION_MACOS_SEATBELT)
            self.assertTrue(prefix, "macOS must enable sandbox-exec Seatbelt wrapper")
        if prefix:
            with tempfile.TemporaryDirectory() as tmp:
                env = build_stripped_env(
                    Path(tmp),
                    platform_name=plat,
                    proxy_url="http://127.0.0.1:1",
                )
                result = verify_direct_tcp_blocked(mode, prefix, env=env)
                self.assertTrue(result["enforced"])
                self.assertTrue(result["blocked"])
                self.assertEqual(result["canary_connections"], 0)
        else:
            self.assertEqual(mode, NETWORK_ISOLATION_PROXY_AND_ENV)
            result = verify_direct_tcp_blocked(mode, prefix)
            self.assertFalse(result["enforced"])
            self.assertFalse(result["blocked"])

    def test_synthetic_elf_rom_is_clean_room_z64_with_mips_elf_header(self) -> None:
        rom = build_synthetic_elf_rom()
        self.assertEqual(len(rom), 0x4000)
        self.assertEqual(rom[0:4], bytes([0x80, 0x37, 0x12, 0x40]))
        self.assertEqual(rom[0x40:0x1000], bytes(0x1000 - 0x40))
        self.assertEqual(rom[0x1900:0x1904], b"\x7fELF")
        self.assertEqual(rom[0x1904], 1)  # ELFCLASS32
        self.assertEqual(rom[0x1905], 2)  # ELFDATA2MSB
        e_type, e_machine = struct.unpack_from(">HH", rom, 0x1910)
        self.assertEqual((e_type, e_machine), (2, 8))  # ET_EXEC, EM_MIPS

    def test_doctor_validator_accepts_needs_setup_macos_clt_and_windows_gnullvm(self) -> None:
        macos_clt_missing = {
            "relay": "skipped",
            "rustc": None,
            "native_setup_plan": {
                "schema": "fn64.native-setup-plan.v1",
                "status": "needs_setup",
                "pinned_rustc_version": "1.100.0",
                "target_triple": "aarch64-apple-darwin",
                "abi_lane": "aarch64-apple-darwin",
                "detected_tools": {
                    "layer1_engine": None,
                    "rustc": None,
                    "rustup": None,
                    "linker": None,
                },
                "missing_layers": [
                    {"id": "macos_apple_clt", "title": "Apple CLT", "reason": "missing"},
                    {"id": "layer2_toolchain", "title": "Rust 1.100.0", "reason": "missing"},
                    {"id": "layer1_engine", "title": "Layer 1", "reason": "missing"},
                ],
                "total_download_bytes": 113_000_000,
                "remediation_steps": [
                    {"title": "Install Apple CLT", "command": "xcode-select --install"}
                ],
            },
        }
        summary = validate_doctor_json(
            macos_clt_missing,
            platform_name="darwin",
            expect_missing_clt=True,
            expect_virgin_no_linker=True,
        )
        self.assertEqual(summary["status"], "needs_setup")
        self.assertFalse(summary["linker_detected"])

        win_virgin = {
            "relay": "skipped",
            "rustc": None,
            "native_setup_plan": {
                "schema": "fn64.native-setup-plan.v1",
                "status": "needs_setup",
                "pinned_rustc_version": "1.100.0",
                "target_triple": "x86_64-pc-windows-gnullvm",
                "abi_lane": "windows-gnullvm",
                "detected_tools": {
                    "layer1_engine": None,
                    "rustc": None,
                    "rustup": None,
                    "linker": None,
                },
                "missing_layers": [
                    {"id": "windows_gnullvm_stubs", "title": "lld + stubs", "reason": "no MSVC"},
                    {"id": "layer2_toolchain", "title": "Rust 1.100.0", "reason": "missing"},
                    {"id": "layer1_engine", "title": "Layer 1", "reason": "missing"},
                ],
                "total_download_bytes": 131_000_000,
                "remediation_steps": [
                    {"title": "Download gnullvm stubs", "command": None}
                ],
            },
        }
        win_summary = validate_doctor_json(
            win_virgin,
            platform_name="win32",
            expect_virgin_no_linker=True,
        )
        self.assertEqual(win_summary["abi_lane"], "windows-gnullvm")

    def test_doctor_validator_rejects_leaked_rustc_or_network_relay(self) -> None:
        leaked = {
            "relay": "skipped",
            "rustc": "rustc 1.100.0",
            "native_setup_plan": {
                "schema": "fn64.native-setup-plan.v1",
                "status": "needs_setup",
                "pinned_rustc_version": "1.100.0",
                "detected_tools": {"layer1_engine": None, "rustc": None, "rustup": None},
                "missing_layers": [{"id": "layer1_engine"}, {"id": "layer2_toolchain"}],
                "remediation_steps": [{"title": "install"}],
            },
        }
        with self.assertRaises(AssertionError):
            validate_doctor_json(leaked, platform_name="darwin")

        relay_live = dict(leaked, rustc=None, relay="reachable")
        with self.assertRaises(AssertionError):
            validate_doctor_json(relay_live, platform_name="darwin")

    def test_version_and_trial_validators_enforce_contracts(self) -> None:
        self.assertEqual(validate_version_output("fn64 0.1.0\n", ""), "fn64 0.1.0")
        with self.assertRaises(AssertionError):
            validate_version_output("thread 'main' panicked at foo.rs:1", "")

        trial_out = "\n".join(
            json.dumps(
                {
                    "schema": "fn64.trial-start.v1",
                    "fields": f,
                    "flat": False,
                    "compiled": 0,
                }
            )
            for f in (10, 300, 600)
        )
        res = validate_trial_start_output(trial_out, "")
        self.assertEqual(res["final_fields"], 600)
        self.assertEqual(res["compiled_entries"], 0)
        self.assertFalse(res["flat"])

        bad_trial = json.dumps(
            {"schema": "fn64.trial-start.v1", "fields": 100, "flat": True, "compiled": 0}
        )
        with self.assertRaises(AssertionError):
            validate_trial_start_output(bad_trial, "")


def run_unit_tests(verbosity: int = 2) -> int:
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(ZeroDevSandboxTests)
    result = unittest.TextTestRunner(verbosity=verbosity).run(suite)
    return 0 if result.wasSuccessful() else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Clean-PATH zero-dev-tools sandbox verifier for fn64."
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run the fast offline Python unittest suite (no binary or network needed).",
    )
    parser.add_argument(
        "--run-all",
        action="store_true",
        help="Run both --self-test and live sandbox verification against --fn64.",
    )
    parser.add_argument(
        "--fn64",
        default=None,
        help="Path to the built fn64 executable (auto-discovered under target/ if omitted).",
    )
    parser.add_argument(
        "--virgin-vm",
        action="store_true",
        help="Assert zero host linker/SDK detected (for Tier 2 virgin macOS/Windows VMs).",
    )
    parser.add_argument(
        "--skip-instant-play",
        action="store_true",
        help="Skip the synthetic ELF-boot ROM inspect and --trial-start Instant Play probe.",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=120,
        help="Timeout in seconds for headless Instant Play trial (default: 120).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print the live sandbox verification report as JSON.",
    )
    args = parser.parse_args(argv)

    if args.self_test and not args.run_all:
        return run_unit_tests()

    if args.run_all:
        rc = run_unit_tests(verbosity=1 if args.json else 2)
        if rc != 0:
            return rc

    fn64_bin = discover_fn64_binary(args.fn64)
    report = run_live_sandbox(
        fn64_bin,
        virgin_vm=args.virgin_vm,
        skip_instant_play=args.skip_instant_play,
        timeout_secs=args.timeout,
    )
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(f"PASS zero-dev-sandbox ({report['platform']})")
        print(f"  binary: {report['binary']}")
        print(f"  stripped PATH: {report['stripped_path']}")
        print(f"  network isolation: {report['network_isolation']}")
        dtc = report["direct_tcp_negative_control"]
        print(
            f"  direct-TCP negative control: enforced={dtc['enforced']} "
            f"blocked={dtc['blocked']} canary_hits={dtc['canary_connections']}"
        )
        print(f"  version: {report['version']}")
        doc = report["doctor"]
        print(
            f"  doctor: status={doc['status']} target={doc['target_triple']} "
            f"abi={doc['abi_lane']} missing={doc['missing_layers']}"
        )
        if report["macos_missing_clt_probe"] is not None:
            clt = report["macos_missing_clt_probe"]
            print(
                f"  macos missing-CLT probe: status={clt['status']} "
                f"linker_detected={clt['linker_detected']} missing={clt['missing_layers']}"
            )
        if report["synthetic_inspect"] is not None:
            ins = report["synthetic_inspect"]
            print(
                f"  synthetic inspect: boot_ready={ins['boot_ready']} "
                f"engine_available={ins['engine_available']} sha256={ins['sha256'][:12]}"
            )
        if report["instant_play_trial"] is not None:
            tr = report["instant_play_trial"]
            print(
                f"  instant play trial: fields={tr['final_fields']} "
                f"compiled={tr['compiled_entries']} flat={tr['flat']} reports={tr['progress_reports']}"
            )
        print(f"  proxy trap connections: {report['proxy_trap_connections']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
