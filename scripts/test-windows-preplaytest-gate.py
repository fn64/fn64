#!/usr/bin/env python3
"""Unit tests for scripts/windows-preplaytest-gate.py (macOS/Linux/Windows).

Exercises every gate check using synthetic PE32+ bytes, mocked subprocess
results, synthetic fn64.log streams (including rotation), and neutral
clean-room titles. Zero Windows loader, GPU, or retail ROMs required.
"""

from __future__ import annotations

import hashlib
import importlib.util
import io
import json
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import patch

SCRIPTS_DIR = Path(__file__).resolve().parent


def _load_module(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS_DIR / filename)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {filename}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


gate = _load_module("windows_preplaytest_gate", "windows-preplaytest-gate.py")

CANONICAL_ICON_SIZES = (
    (16, 16),
    (24, 24),
    (32, 32),
    (48, 48),
    (64, 64),
    (128, 128),
    (0, 0),  # 256x256 in ICO/GRPICONDIR encoding
)


def build_synthetic_rsrc(
    rsrc_rva: int,
    *,
    frames: tuple[tuple[int, int, int, int], ...] | None = None,
    include_group: bool = True,
    include_icons: bool = True,
    icon_size_override: dict[int, int] | None = None,
) -> bytes:
    """Build a valid PE32+ .rsrc section with RT_GROUP_ICON and N RT_ICON entries.

    Each tuple in `frames` is (width, height, resource_id, payload_size).
    """
    if frames is None:
        frames = tuple(
            (w, h, idx + 1, 40 + idx * 8)
            for idx, (w, h) in enumerate(CANONICAL_ICON_SIZES)
        )
    rsrc = bytearray(4096)
    root_id_entries: list[tuple[int, int]] = []
    root_count = int(include_icons) + int(include_group)
    cursor = 16 + root_count * 8

    def align4(val: int) -> int:
        return (val + 3) & ~3

    def alloc_leaf(payload: bytes) -> int:
        nonlocal cursor
        lvl3 = cursor
        data_entry = lvl3 + 24
        data_off = data_entry + 16
        cursor = align4(data_off + len(payload))
        assert cursor <= len(rsrc), f"rsrc buffer overflow ({cursor} > {len(rsrc)})"
        # Level 3: Language directory (1 entry, en-US 0x0409)
        struct.pack_into("<HH", rsrc, lvl3 + 12, 0, 1)
        struct.pack_into("<II", rsrc, lvl3 + 16, 0x0409, data_entry)
        # IMAGE_RESOURCE_DATA_ENTRY (RVA, Size, CodePage, Reserved)
        struct.pack_into("<IIII", rsrc, data_entry, rsrc_rva + data_off, len(payload), 0, 0)
        rsrc[data_off:data_off + len(payload)] = payload
        return lvl3

    if include_icons:
        lvl2_icons = cursor
        cursor = align4(lvl2_icons + 16 + len(frames) * 8)
        struct.pack_into("<HH", rsrc, lvl2_icons + 12, 0, len(frames))
        for idx, (_w, _h, res_id, payload_size) in enumerate(frames):
            actual_size = (
                icon_size_override[res_id]
                if icon_size_override and res_id in icon_size_override
                else payload_size
            )
            payload = bytes([(idx + 1) & 0xFF]) * actual_size
            lvl3 = alloc_leaf(payload)
            struct.pack_into(
                "<II",
                rsrc,
                lvl2_icons + 16 + idx * 8,
                res_id,
                0x8000_0000 | lvl3,
            )
        root_id_entries.append((3, 0x8000_0000 | lvl2_icons))

    if include_group:
        group_payload = bytearray()
        group_payload.extend(struct.pack("<HHH", 0, 1, len(frames)))
        for w, h, res_id, payload_size in frames:
            group_payload.extend(
                struct.pack("<BBBBHHIH", w, h, 0, 0, 1, 32, payload_size, res_id)
            )
        lvl2_group = cursor
        cursor = align4(lvl2_group + 16 + 8)
        lvl3_group = alloc_leaf(bytes(group_payload))
        struct.pack_into("<HH", rsrc, lvl2_group + 12, 0, 1)
        struct.pack_into("<II", rsrc, lvl2_group + 16, 1, 0x8000_0000 | lvl3_group)
        root_id_entries.append((14, 0x8000_0000 | lvl2_group))

    struct.pack_into("<HH", rsrc, 12, 0, len(root_id_entries))
    for idx, (res_type, off) in enumerate(root_id_entries):
        struct.pack_into("<II", rsrc, 16 + idx * 8, res_type, off)
    return bytes(rsrc)


def build_synthetic_pe(
    *,
    dll: bytes = b"KERNEL32.dll",
    with_rsrc: bool = True,
    rsrc_bytes: bytes | None = None,
) -> bytes:
    """Build a minimal valid Windows x64 PE32+ image with optional .rsrc."""
    rsrc_data = (
        rsrc_bytes
        if rsrc_bytes is not None
        else (build_synthetic_rsrc(8192) if with_rsrc else b"")
    )
    total_size = 1024 + (len(rsrc_data) if with_rsrc else 0)
    image = bytearray(total_size)
    image[:2] = b"MZ"
    struct.pack_into("<I", image, 60, 128)
    struct.pack_into("<4sH", image, 128, b"PE\0\0", 0x8664)
    struct.pack_into("<H", image, 152, 0x20B)  # PE32+
    struct.pack_into("<H", image, 220, 2)      # Windows GUI subsystem
    struct.pack_into("<H", image, 134, 2 if with_rsrc else 1)
    struct.pack_into("<H", image, 148, 240)
    struct.pack_into("<I", image, 152 + 108, 16)
    struct.pack_into("<II", image, 152 + 112 + 8, 4096, 40)
    struct.pack_into("<8sIIII", image, 392, b".rdata", 512, 4096, 512, 512)
    struct.pack_into("<I", image, 512 + 12, 4096 + 128)
    image[640:640 + len(dll)] = dll
    if with_rsrc:
        rsrc_rva = 8192
        struct.pack_into("<II", image, 152 + 112 + 2 * 8, rsrc_rva, len(rsrc_data))
        struct.pack_into(
            "<8sIIII",
            image,
            432,
            b".rsrc",
            len(rsrc_data),
            rsrc_rva,
            len(rsrc_data),
            1024,
        )
        image[1024:1024 + len(rsrc_data)] = rsrc_data
    return bytes(image)


def healthy_doctor_payload(rev: str = "53b52889c54ef4df11b0f464cf95624d7428c5d9") -> dict:
    return {
        "version": "0.1.0",
        "binary_sha256": "a" * 64,
        "engine_revision": rev,
        "installed_revision": rev,
        "revision_match": True,
        "engine_error": None,
        "rustc": "rustc 1.88.0 (synthetic)",
        "platform": "windows",
        "gpu_backends": "DX12 | VULKAN",
        "relay": "skipped",
        "cache_bytes": 1024,
    }


def healthy_live_log_lines(
    *,
    p95_ms: float = 8.40,
    avg_ms: float = 4.12,
    lane: str = "Native AOT",
    extra_lines: list[str] | None = None,
) -> list[str]:
    lines = [
        "[2026-12-31T12:00:00Z] [INFO] [startup] fn64 version=0.1.0 commit=53b52889c54e target=windows/x86_64 mode=portable isolated=false",
        "[2026-12-31T12:00:01Z] [INFO] [startup] fn64 version=0.1.0 commit=53b52889c54e target=windows/x86_64 mode=native isolated=false",
        f"[2026-12-31T12:00:01Z] [INFO] [game] rom_launch sha8=1234abcd lane={lane} renderer=wgpu netplay=false",
        "[2026-12-31T12:00:01Z] [INFO] [audio] audio_init_ok backend=cpal guest_hz=32000 stream_hz=48000 muted=false",
        '[2026-12-31T12:00:02Z] [INFO] [video] game_window_open adapter="Synthetic GPU" device_type=DiscreteGpu backend=Dx12 render_scale=2x msaa=Off present_mode=Fifo renderer=wgpu size=1280x960',
        f'[2026-12-31T12:00:21Z] [INFO] [perf] session_exit exit_path=window-close fields=1200 avg_ms={avg_ms:.2f} p95_ms={p95_ms:.2f} max_ms=11.20 over_budget=0 adapter="Synthetic GPU" device_type=DiscreteGpu backend=Dx12 render_scale=2x msaa=Off renderer=wgpu',
    ]
    if extra_lines:
        lines.extend(extra_lines)
    return lines


class PeIconAuditTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.exe = self.root / "fn64.exe"

    def test_canonical_seven_frame_icon_passes_and_reuses_package_windows(self):
        self.exe.write_bytes(build_synthetic_pe())
        pkg = gate.load_package_windows()
        with patch.object(
            pkg, "check_pe_icon_resource", wraps=pkg.check_pe_icon_resource
        ) as spy:
            res = gate.audit_pe_icon(self.exe)
        spy.assert_called_once()
        self.assertEqual(res.status, gate.CheckStatus.PASS, res.summary)
        self.assertEqual(res.metrics["frame_count"], 7)
        self.assertEqual(res.metrics["rt_icon_ids"], [1, 2, 3, 4, 5, 6, 7])
        self.assertEqual(
            res.metrics["dimensions"],
            ["16x16", "24x24", "32x32", "48x48", "64x64", "128x128", "256x256"],
        )

    def test_single_frame_icon_fails_seven_frame_gate(self):
        one_frame = ((16, 16, 1, 40),)
        self.exe.write_bytes(
            build_synthetic_pe(rsrc_bytes=build_synthetic_rsrc(8192, frames=one_frame))
        )
        res = gate.audit_pe_icon(self.exe)
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertIn("frame count is 1, expected 7", res.summary)

    def test_non_canonical_icon_ids_fail(self):
        shifted = tuple(
            (w, h, idx + 2, 40) for idx, (w, h) in enumerate(CANONICAL_ICON_SIZES)
        )
        self.exe.write_bytes(
            build_synthetic_pe(rsrc_bytes=build_synthetic_rsrc(8192, frames=shifted))
        )
        res = gate.audit_pe_icon(self.exe)
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertIn("expected [1, 2, 3, 4, 5, 6, 7]", res.summary)

    def test_missing_rsrc_or_group_or_mismatched_size_fails(self):
        cases = [
            ("missing_rsrc", build_synthetic_pe(with_rsrc=False), "resource table"),
            (
                "missing_group",
                build_synthetic_pe(
                    rsrc_bytes=build_synthetic_rsrc(8192, include_group=False)
                ),
                "RT_GROUP_ICON",
            ),
            (
                "missing_icons",
                build_synthetic_pe(
                    rsrc_bytes=build_synthetic_rsrc(8192, include_icons=False)
                ),
                "RT_ICON",
            ),
            (
                "size_mismatch",
                build_synthetic_pe(
                    rsrc_bytes=build_synthetic_rsrc(8192, icon_size_override={3: 99})
                ),
                "RT_ICON",
            ),
            ("not_pe", b"NOT_A_PE_BINARY" * 16, "DOS header"),
        ]
        for label, blob, expected_substr in cases:
            with self.subTest(case=label):
                self.exe.write_bytes(blob)
                res = gate.audit_pe_icon(self.exe)
                self.assertEqual(res.status, gate.CheckStatus.FAIL)
                self.assertIn(expected_substr, res.summary)

    def test_missing_exe_fails_loudly(self):
        res = gate.audit_pe_icon(self.root / "missing.exe")
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertIn("Executable not found", res.summary)

    def test_audit_pe_icon_catches_struct_and_os_errors_cleanly(self):
        self.exe.write_bytes(build_synthetic_pe())
        pkg = gate.load_package_windows()
        with patch.object(pkg, "check_pe_icon_resource", side_effect=struct.error("short unpack")):
            res = gate.audit_pe_icon(self.exe)
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertIn("short unpack", res.summary)

    def test_local_dynamic_crt_passes_default_but_fails_strict_portable_pe(self):
        # Local install-desktop-app.py builds link dynamic CRT (VCRUNTIME140.dll).
        self.exe.write_bytes(build_synthetic_pe(dll=b"VCRUNTIME140.dll"))
        res_local = gate.audit_pe_icon(self.exe, strict_portable_pe=False)
        self.assertEqual(res_local.status, gate.CheckStatus.PASS, res_local.summary)
        self.assertFalse(res_local.metrics["strict_portable_pe"])

        res_strict = gate.audit_pe_icon(self.exe, strict_portable_pe=True)
        self.assertEqual(res_strict.status, gate.CheckStatus.FAIL)
        self.assertIn("Visual C++ runtime", res_strict.summary)
        self.assertTrue(res_strict.metrics["strict_portable_pe"])

        # Static-CRT release zip binary passes --strict-portable-pe and invokes check_pe.
        self.exe.write_bytes(build_synthetic_pe(dll=b"KERNEL32.dll"))
        pkg = gate.load_package_windows()
        with patch.object(pkg, "check_pe", wraps=pkg.check_pe) as spy:
            res_release = gate.audit_pe_icon(self.exe, strict_portable_pe=True)
        spy.assert_called_once()
        self.assertEqual(res_release.status, gate.CheckStatus.PASS, res_release.summary)
        self.assertIn("strict portable PE", res_release.summary)


class DoctorCheckTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.exe = self.root / "fn64.exe"
        self.exe.write_bytes(build_synthetic_pe())

    def test_healthy_doctor_passes_with_prefix_and_full_rev(self):
        full_rev = "53b52889c54ef4df11b0f464cf95624d7428c5d9"
        payload = json.dumps(healthy_doctor_payload(full_rev))

        def runner(cmd, _timeout):
            self.assertEqual(cmd, [str(self.exe), "--json", "doctor"])
            return gate.CommandResult(0, payload, "", 0.12)

        for expected in (None, full_rev, full_rev[:12], full_rev[:7].upper()):
            with self.subTest(expected=expected):
                res = gate.run_doctor_check(self.exe, expected_rev=expected, runner=runner)
                self.assertEqual(res.status, gate.CheckStatus.PASS, res.summary)

    def test_doctor_fails_on_engine_error_revision_mismatch_or_missing_rustc(self):
        cases = [
            ("engine_error", {"engine_error": "missing engine.json"}, "engine_error"),
            ("revision_match_false", {"revision_match": False}, "revision_match"),
            ("revision_match_none", {"revision_match": None}, "revision_match"),
            ("missing_rustc", {"rustc": None}, "rustc"),
            ("empty_rustc", {"rustc": "   "}, "rustc"),
        ]
        for label, patch_fields, needle in cases:
            with self.subTest(case=label):
                doc = healthy_doctor_payload()
                doc.update(patch_fields)
                runner = lambda _c, _t, body=json.dumps(doc): gate.CommandResult(0, body, "", 0.1)
                res = gate.run_doctor_check(self.exe, runner=runner)
                self.assertEqual(res.status, gate.CheckStatus.FAIL)
                self.assertIn(needle, res.summary)

    def test_doctor_fails_when_expected_rev_does_not_match(self):
        doc = healthy_doctor_payload("1111111222222233333334444444555555566666")
        runner = lambda _c, _t: gate.CommandResult(0, json.dumps(doc), "", 0.1)
        res = gate.run_doctor_check(self.exe, expected_rev="53b52889c54e", runner=runner)
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertIn("--expected-rev", res.summary)

    def test_doctor_handles_nonzero_exit_invalid_json_and_timeout(self):
        res_rc = gate.run_doctor_check(
            self.exe,
            runner=lambda _c, _t: gate.CommandResult(1, "", "boom", 0.1),
        )
        self.assertEqual(res_rc.status, gate.CheckStatus.FAIL)
        self.assertIn("exited with code 1", res_rc.summary)

        res_bad = gate.run_doctor_check(
            self.exe,
            runner=lambda _c, _t: gate.CommandResult(0, "not-json", "", 0.1),
        )
        self.assertEqual(res_bad.status, gate.CheckStatus.FAIL)
        self.assertIn("invalid JSON", res_bad.summary)

        res_to = gate.run_doctor_check(
            self.exe,
            runner=lambda _c, _t: gate.CommandResult(-1, "", "", 30.0, timed_out=True),
        )
        self.assertEqual(res_to.status, gate.CheckStatus.FAIL)
        self.assertIn("timed out", res_to.summary)


class NativeCompileCheckTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.exe = self.root / "fn64.exe"
        self.exe.write_bytes(build_synthetic_pe())
        # Deliberately include [!] brackets in filename to prove literal paths never glob.
        self.rom = self.root / "Sample Game 01 (USA) [!].z64"
        self.rom.write_bytes(b"\x80\x37\x12\x40" + b"\x00" * 60)

    def test_json_recompile_passing_coverage_and_literal_bracket_path(self):
        captured_cmd: list[str] = []
        payload = json.dumps({
            "built": 1,
            "resumed": 0,
            "duplicates": 0,
            "failed": 0,
            "results": [
                {
                    "status": "built",
                    "output": str(self.root / "aot-cache" / "abcd" / "game.exe"),
                    "functions": 412,
                    "native_percent": 92.5,
                    "sha256": "b" * 64,
                    "source": str(self.rom),
                }
            ],
        })

        def runner(cmd, _timeout):
            captured_cmd.extend(cmd)
            return gate.CommandResult(0, payload, "", 14.2)

        res = gate.run_native_compile_check(self.exe, self.rom, runner=runner)
        self.assertEqual(res.status, gate.CheckStatus.PASS, res.summary)
        self.assertIn(str(self.rom), captured_cmd)
        self.assertIn("--into-app-cache", captured_cmd)
        self.assertAlmostEqual(res.metrics["native_percent"], 92.5)
        self.assertEqual(res.metrics["functions"], 412)
        self.assertAlmostEqual(res.metrics["compile_elapsed_s"], 14.2)

    def test_text_table_fallback_parses_coverage(self):
        text_out = (
            "Status     Functions    Native   Source -> Output\n"
            "built            305     88.4%   Sample Game 01 (USA) [!].z64 -> game.exe\n"
            "1 built, 0 reused, 0 duplicates, 0 failed\n"
        )
        res = gate.run_native_compile_check(
            self.exe,
            self.rom,
            runner=lambda _c, _t: gate.CommandResult(0, text_out, "", 9.5),
        )
        self.assertEqual(res.status, gate.CheckStatus.PASS, res.summary)
        self.assertAlmostEqual(res.metrics["native_percent"], 88.4)
        self.assertEqual(res.metrics["functions"], 305)

    def test_low_coverage_and_nonzero_exit_fail(self):
        low_payload = json.dumps({
            "built": 1,
            "resumed": 0,
            "duplicates": 0,
            "failed": 0,
            "results": [{"status": "built", "functions": 50, "native_percent": 41.2}],
        })
        res_low = gate.run_native_compile_check(
            self.exe,
            self.rom,
            min_native_pct=75.0,
            runner=lambda _c, _t: gate.CommandResult(0, low_payload, "", 4.0),
        )
        self.assertEqual(res_low.status, gate.CheckStatus.FAIL)
        self.assertIn("41.2% < minimum 75.0%", res_low.summary)

        res_fail = gate.run_native_compile_check(
            self.exe,
            self.rom,
            runner=lambda _c, _t: gate.CommandResult(
                1, json.dumps({"error": "compiler missing"}), "", 0.5
            ),
        )
        self.assertEqual(res_fail.status, gate.CheckStatus.FAIL)
        self.assertIn("exited with code 1", res_fail.summary)

    def test_resolve_rom_list_joins_literally_with_brackets(self):
        roms = gate.resolve_rom_list(
            None,
            self.root,
            ["Sample Game 01 (USA) [!].z64"],
        )
        self.assertEqual(roms, [self.rom])
        self.assertTrue(roms[0].is_file())
        with self.assertRaises(ValueError):
            gate.resolve_rom_list(None, self.root, [])
        with self.assertRaises(ValueError):
            gate.resolve_rom_list(None, None, ["Sample Game 01 (USA) [!].z64"])


class LiveBootAndLogHealthTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.exe = self.root / "fn64.exe"
        self.exe.write_bytes(build_synthetic_pe())
        self.rom = self.root / "Sample Game 01 (USA) [!].z64"
        self.rom.write_bytes(b"\x80\x37\x12\x40" + b"SYNTH_ROM_DATA" * 8)
        self.data_dir = self.root / "data"
        self.data_dir.mkdir()
        self.log_path = self.data_dir / "fn64.log"

    def test_stale_errors_before_snapshot_are_ignored_and_new_healthy_lines_pass(self):
        # Pre-existing ERROR and panic lines from an earlier session MUST be ignored.
        self.log_path.write_text(
            "[2026-12-30T00:00:00Z] [ERROR] [panic] panic (old.rs:99)\n"
            "[2026-12-30T00:00:01Z] [INFO] [game] rom_launch sha8=00000000 lane=Instant Play renderer=wgpu netplay=false\n",
            encoding="utf-8",
        )

        def fake_live_runner(cmd, _dur, _grace, _native):
            self.assertIn("--rom", cmd)
            self.assertIn("--build-first", cmd)
            with self.log_path.open("a", encoding="utf-8") as fh:
                for line in healthy_live_log_lines(p95_ms=9.25, avg_ms=4.50):
                    fh.write(line + "\n")
            return gate.LiveSessionOutcome(
                returncode=0,
                stdout="",
                stderr="",
                elapsed_s=2.1,
                observed_window_titles=["Sample Game 01 \u2014 Paused"],
            )

        res = gate.run_live_boot_check(
            self.exe,
            self.rom,
            data_dir=self.data_dir,
            expect_title="Sample Game 01",
            live_runner=fake_live_runner,
        )
        self.assertEqual(res.status, gate.CheckStatus.PASS, res.summary)
        self.assertEqual(res.metrics["error_count"], 0)
        self.assertEqual(res.metrics["panic_count"], 0)
        self.assertAlmostEqual(res.metrics["p95_ms"], 9.25)
        self.assertAlmostEqual(res.metrics["avg_ms"], 4.50)
        self.assertTrue(res.metrics["native_lane_confirmed"])

    def test_log_rotation_during_live_boot_is_handled_without_losing_lines(self):
        # Seed a log file larger than what the rotated post-launch file will be.
        old_padding = "[2026-12-30T00:00:00Z] [INFO] [startup] old line\n" * 40
        self.log_path.write_text(old_padding, encoding="utf-8")
        rotated_path = self.data_dir / "fn64.log.1"

        def fake_rotating_runner(_cmd, _dur, _grace, _native):
            # Simulate fn64 rotating old + launch lines to fn64.log.1 and writing exit to new fn64.log.
            lines = healthy_live_log_lines(p95_ms=7.10)
            rotated_path.write_text(
                old_padding + "\n".join(lines[:3]) + "\n",
                encoding="utf-8",
            )
            self.log_path.write_text("\n".join(lines[3:]) + "\n", encoding="utf-8")
            return gate.LiveSessionOutcome(
                returncode=0, stdout="", stderr="", elapsed_s=2.0, observed_window_titles=[]
            )

        res = gate.run_live_boot_check(
            self.exe,
            self.rom,
            data_dir=self.data_dir,
            live_runner=fake_rotating_runner,
        )
        self.assertEqual(res.status, gate.CheckStatus.PASS, res.summary)
        self.assertTrue(res.metrics["native_lane_confirmed"])
        self.assertAlmostEqual(res.metrics["p95_ms"], 7.10)

    def test_instant_play_fallback_fails_gate(self):
        def fake_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text(
                "\n".join(healthy_live_log_lines(lane="Instant Play")) + "\n",
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(0, "", "", 1.5, [])

        res = gate.run_live_boot_check(
            self.exe, self.rom, data_dir=self.data_dir, live_runner=fake_runner
        )
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertIn("explicit rom_launch lane=Native AOT not confirmed", res.summary)

    def test_error_and_panic_lines_fail_gate(self):
        for label, extra, stderr, expected_msg in [
            (
                "log_error",
                ["[2026-12-31T12:00:05Z] [ERROR] [gpu] presenter_setup_failed lost"],
                "",
                "[ERROR]",
            ),
            (
                "log_panic",
                ["[2026-12-31T12:00:05Z] [ERROR] [panic] panic (window.rs:42)"],
                "",
                "panic",
            ),
            (
                "stderr_panicked",
                [],
                "thread 'fn64-emu' panicked at crates/fn64-shell/src/main.rs:100",
                "panic",
            ),
        ]:
            with self.subTest(case=label):
                if self.log_path.exists():
                    self.log_path.unlink()

                def fake_runner(_cmd, _dur, _grace, _native, ex=extra, se=stderr):
                    self.log_path.write_text(
                        "\n".join(healthy_live_log_lines(extra_lines=ex)) + "\n",
                        encoding="utf-8",
                    )
                    return gate.LiveSessionOutcome(0, "", se, 1.0, [])

                res = gate.run_live_boot_check(
                    self.exe, self.rom, data_dir=self.data_dir, live_runner=fake_runner
                )
                self.assertEqual(res.status, gate.CheckStatus.FAIL)
                self.assertIn(expected_msg, res.summary)

    def test_high_p95_and_audio_underruns_fail_gate(self):
        def slow_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text(
                "\n".join(healthy_live_log_lines(p95_ms=22.50)) + "\n",
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(0, "", "", 1.0, [])

        res_slow = gate.run_live_boot_check(
            self.exe,
            self.rom,
            data_dir=self.data_dir,
            max_p95_ms=16.67,
            live_runner=slow_runner,
        )
        self.assertEqual(res_slow.status, gate.CheckStatus.FAIL)
        self.assertIn("22.50 ms > limit 16.67 ms", res_slow.summary)

        self.log_path.unlink()

        def underrun_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text(
                "\n".join(
                    healthy_live_log_lines(
                        p95_ms=8.10,
                        extra_lines=[
                            "[2026-12-31T12:00:10Z] [WARN] [audio] stream_stats underruns=3 fps=59.9"
                        ],
                    )
                )
                + "\n",
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(0, "", "", 1.0, [])

        res_ur = gate.run_live_boot_check(
            self.exe, self.rom, data_dir=self.data_dir, live_runner=underrun_runner
        )
        self.assertEqual(res_ur.status, gate.CheckStatus.FAIL)
        self.assertIn("underruns=3", res_ur.summary)
        self.assertAlmostEqual(res_ur.metrics["fps"], 59.9)

    def test_expect_title_catches_stale_raw_header_and_supports_manifest(self):
        def wrong_header_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text(
                "\n".join(healthy_live_log_lines()) + "\n",
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(
                0, "", "", 1.0, observed_window_titles=["SpellCraft"]
            )

        res_wrong = gate.run_live_boot_check(
            self.exe,
            self.rom,
            data_dir=self.data_dir,
            expect_title="Synthetic Runner 64",
            live_runner=wrong_header_runner,
        )
        self.assertEqual(res_wrong.status, gate.CheckStatus.FAIL)
        self.assertIn("title mismatch", res_wrong.summary)
        self.assertIn("SpellCraft", res_wrong.summary)

        # Also verify exact-SHA art-manifest.json fallback when window titles are absent.
        self.log_path.unlink()
        rom_sha = hashlib.sha256(self.rom.read_bytes()).hexdigest()
        cache_dir = self.data_dir / "cache"
        cache_dir.mkdir(parents=True, exist_ok=True)
        (cache_dir / "art-manifest.json").write_text(
            json.dumps({"entries": [{"sha256": rom_sha, "title": "Synthetic Runner 64"}]}),
            encoding="utf-8",
        )

        def headless_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text(
                "\n".join(healthy_live_log_lines()) + "\n",
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(0, "", "", 1.0, observed_window_titles=[])

        res_manifest = gate.run_live_boot_check(
            self.exe,
            self.rom,
            data_dir=self.data_dir,
            expect_title="Synthetic Runner 64",
            live_runner=headless_runner,
        )
        self.assertEqual(res_manifest.status, gate.CheckStatus.PASS, res_manifest.summary)
        self.assertEqual(res_manifest.metrics["manifest_title"], "Synthetic Runner 64")

    def test_p95_with_ms_per_frame_unit_does_not_overwrite_avg_ms(self):
        analysis = gate.analyze_live_boot_log(
            [
                "[2026-12-31T12:00:01Z] [INFO] [game] rom_launch sha8=1234abcd lane=Native AOT renderer=wgpu netplay=false",
                "[2026-12-31T12:00:05Z] [INFO] [perf] session_exit p95=11.4 ms/f p99=14.2 ms/f avg=6.3 ms/f underruns=0",
            ]
        )
        self.assertTrue(analysis.rom_launch_seen)
        self.assertTrue(analysis.session_exit_seen)
        self.assertTrue(analysis.native_lane_confirmed)
        self.assertAlmostEqual(analysis.p95_ms, 11.4)
        self.assertAlmostEqual(analysis.p99_ms, 14.2)
        self.assertAlmostEqual(analysis.avg_ms, 6.3)
        self.assertEqual(analysis.underruns, 0)

    def test_startup_only_mode_native_without_rom_launch_fails(self):
        def startup_only_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text(
                "[2026-12-31T12:00:00Z] [INFO] [startup] fn64 version=0.1.0 commit=53b52889c54e target=windows/x86_64 mode=native isolated=false\n"
                '[2026-12-31T12:00:10Z] [INFO] [perf] session_exit exit_path=window-close fields=600 avg_ms=4.10 p95_ms=7.20 max_ms=9.00 over_budget=0 adapter="Synthetic GPU" device_type=DiscreteGpu backend=Dx12 render_scale=2x msaa=Off renderer=wgpu\n',
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(0, "", "", 2.0, [])

        res = gate.run_live_boot_check(
            self.exe, self.rom, data_dir=self.data_dir, live_runner=startup_only_runner
        )
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertFalse(res.metrics["rom_launch_seen"])
        self.assertFalse(res.metrics["native_lane_confirmed"])
        self.assertIn("rom_launch lane=Native AOT not confirmed", res.summary)

    def test_forced_terminate_fails_live_boot_gate(self):
        def hung_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text(
                "\n".join(healthy_live_log_lines(p95_ms=8.0)) + "\n",
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(
                0, "", "", 28.0, ["Sample Game 01"], forced_terminate=True
            )

        res = gate.run_live_boot_check(
            self.exe, self.rom, data_dir=self.data_dir, live_runner=hung_runner
        )
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertTrue(res.metrics["forced_terminate"])
        self.assertIn("forced termination", res.summary)

    def test_early_exit_fails_live_boot_gate(self):
        def premature_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text(
                "\n".join(healthy_live_log_lines(p95_ms=8.0)) + "\n",
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(
                0, "", "", 1.2, ["Sample Game 01"], early_exit=True
            )

        res = gate.run_live_boot_check(
            self.exe, self.rom, data_dir=self.data_dir, live_runner=premature_runner
        )
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertTrue(res.metrics["early_exit"])
        self.assertIn("exited prematurely", res.summary)

    def test_missing_session_exit_or_p95_fails_live_boot_gate(self):
        no_exit_lines = [
            line for line in healthy_live_log_lines() if "session_exit" not in line
        ]

        def no_exit_runner(_cmd, _dur, _grace, _native):
            self.log_path.write_text("\n".join(no_exit_lines) + "\n", encoding="utf-8")
            return gate.LiveSessionOutcome(0, "", "", 2.0, ["Sample Game 01"])

        res = gate.run_live_boot_check(
            self.exe, self.rom, data_dir=self.data_dir, live_runner=no_exit_runner
        )
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertFalse(res.metrics["session_exit_seen"])
        self.assertIsNone(res.metrics["p95_ms"])
        joined = "\n".join(res.details)
        self.assertIn("missing session_exit", joined)
        self.assertIn("missing p95_ms", joined)

    def test_default_live_session_runner_handles_large_stdout_without_pipe_deadlock(self):
        # Emit >256 KiB of stdout/stderr (larger than OS pipe buffers) to prove temp-file capture never deadlocks.
        import sys as _sys

        cmd = [
            _sys.executable,
            "-c",
            "import sys, time; sys.stdout.write('X' * 300000); sys.stderr.write('Y' * 200000); sys.stdout.flush(); sys.stderr.flush(); time.sleep(0.3)",
        ]
        outcome = gate.default_live_session_runner(cmd, 0.15, 2.0, None)
        self.assertLessEqual(len(outcome.stdout.encode("utf-8")), gate.MAX_CAPTURED_STDIO_BYTES)
        self.assertLessEqual(len(outcome.stderr.encode("utf-8")), gate.MAX_CAPTURED_STDIO_BYTES)
        self.assertTrue(outcome.stdout.endswith("X" * 100))
        self.assertTrue(outcome.stderr.endswith("Y" * 100))

    def test_logs_subdir_fallback_and_unobservable_expect_title_fail_loudly(self):
        logs_subdir_log = self.data_dir / "logs" / "fn64.log"
        logs_subdir_log.parent.mkdir(parents=True, exist_ok=True)

        def subdir_runner(_cmd, _dur, _grace, _native):
            with logs_subdir_log.open("a", encoding="utf-8") as fh:
                for line in healthy_live_log_lines(p95_ms=6.50):
                    fh.write(line + "\n")
            return gate.LiveSessionOutcome(0, "", "", 1.0, observed_window_titles=[])

        res_ok = gate.run_live_boot_check(
            self.exe,
            self.rom,
            data_dir=self.data_dir,
            live_runner=subdir_runner,
        )
        self.assertEqual(res_ok.status, gate.CheckStatus.PASS, res_ok.summary)
        self.assertEqual(Path(res_ok.metrics["log_path"]), logs_subdir_log)

        res_missing_title = gate.run_live_boot_check(
            self.exe,
            self.rom,
            data_dir=self.data_dir,
            expect_title="Sample Game 01",
            live_runner=subdir_runner,
        )
        self.assertEqual(res_missing_title.status, gate.CheckStatus.FAIL)
        self.assertEqual(len(res_missing_title.details), 1)
        self.assertIn("could not be observed", res_missing_title.summary)


class InAppAotHandoffTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.exe = self.root / "fn64.exe"
        self.exe.write_bytes(build_synthetic_pe())
        self.rom = self.root / "Sample Game 01 (USA) [!].z64"
        self.rom.write_bytes(b"\x80\x37\x12\x40" + b"\x42" * 60)
        self.rom_sha = hashlib.sha256(self.rom.read_bytes()).hexdigest()
        self.data_dir = self.root / "data"
        self.data_dir.mkdir()
        self.log_path = self.data_dir / "fn64.log"
        self.cache_dir = self.data_dir / "aot-cache" / self.rom_sha
        self.cache_dir.mkdir(parents=True)
        self.rev = "53b52889c54ef4df11b0f464cf95624d7428c5d9"

    def _write_healthy_cache(self, rev: str | None = None) -> None:
        effective_rev = rev if rev is not None else self.rev
        (self.cache_dir / f"fn64-{self.rom_sha}.exe").write_bytes(b"MZ")
        (self.cache_dir / f"fn64-{self.rom_sha}.json").write_text(
            json.dumps({
                "schema": "fn64.aot-receipt.v1",
                "timing_revision": "v1",
                "engine_revision": effective_rev,
                "executable_sha256": "d" * 64,
                "build_secs": 5.2,
            }),
            encoding="utf-8",
        )

    def test_healthy_cache_and_play_relaunch_handoff_pass(self):
        self._write_healthy_cache()
        captured_cmd: list[str] = []

        def fake_play_runner(cmd, _dur, _grace, _native):
            captured_cmd.extend(cmd)
            with self.log_path.open("a", encoding="utf-8") as fh:
                for line in healthy_live_log_lines(lane="Native AOT"):
                    fh.write(line + "\n")
            return gate.LiveSessionOutcome(0, "", "", 1.1, ["Sample Game 01"])

        res = gate.run_inapp_aot_handoff_check(
            self.exe,
            self.rom,
            expected_rev=self.rev[:12],
            data_dir=self.data_dir,
            live_runner=fake_play_runner,
        )
        self.assertEqual(res.status, gate.CheckStatus.PASS, res.summary)
        self.assertEqual(captured_cmd, [str(self.exe), "play", str(self.rom)])
        self.assertFalse(res.metrics["failed_json_present"])
        self.assertTrue(res.metrics["relaunch_native_lane_confirmed"])

    def test_failed_json_with_lnk1104_build_log_fails_loudly(self):
        # Reproduce the live Windows MAX_PATH LNK1104 failure in aot-cache/<rom_sha>/.
        (self.cache_dir / "failed.json").write_text(
            json.dumps({
                "schema": "fn64.aot-failure.v1",
                "timing_revision": "v1",
                "engine_revision": self.rev,
                "reason": "compiler exited non-zero (LNK1104)",
            }),
            encoding="utf-8",
        )
        (self.cache_dir / "build.log").write_text(
            "Compiling generated shard...\n"
            "LINK : fatal error LNK1104: cannot open file 'C:\\...\\long_path.exe'\n",
            encoding="utf-8",
        )

        res = gate.run_inapp_aot_handoff_check(
            self.exe,
            self.rom,
            expected_rev=self.rev[:12],
            skip_relaunch=True,
            data_dir=self.data_dir,
        )
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertTrue(res.metrics["failed_json_present"])
        self.assertIn("LNK1104", res.metrics["failed_reason"])
        joined_details = "\n".join(res.details)
        self.assertIn("failed.json present", joined_details)
        self.assertIn("fatal error LNK1104", joined_details)

    def test_receipt_revision_mismatch_fails_loudly(self):
        self._write_healthy_cache(rev="1111111222222233333334444444555555566666")
        res = gate.run_inapp_aot_handoff_check(
            self.exe,
            self.rom,
            expected_rev=self.rev[:12],
            skip_relaunch=True,
            data_dir=self.data_dir,
        )
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertIn("does not match expected revision", res.summary)

    def test_play_relaunch_instant_play_fallback_fails_loudly(self):
        self._write_healthy_cache()

        def fallback_runner(_cmd, _dur, _grace, _native):
            with self.log_path.open("a", encoding="utf-8") as fh:
                for line in healthy_live_log_lines(lane="Instant Play"):
                    fh.write(line + "\n")
            return gate.LiveSessionOutcome(0, "", "", 1.0, [])

        res = gate.run_inapp_aot_handoff_check(
            self.exe,
            self.rom,
            expected_rev=self.rev[:12],
            data_dir=self.data_dir,
            live_runner=fallback_runner,
        )
        self.assertEqual(res.status, gate.CheckStatus.FAIL)
        self.assertIn("did not hand off to explicit rom_launch lane=Native AOT", res.summary)

    def test_play_relaunch_forced_terminate_early_exit_and_post_crashed_json_fail(self):
        self._write_healthy_cache()

        def hung_runner(_cmd, _dur, _grace, _native):
            with self.log_path.open("a", encoding="utf-8") as fh:
                for line in healthy_live_log_lines(lane="Native AOT"):
                    fh.write(line + "\n")
            return gate.LiveSessionOutcome(0, "", "", 10.0, [], forced_terminate=True)

        res_hung = gate.run_inapp_aot_handoff_check(
            self.exe,
            self.rom,
            expected_rev=self.rev[:12],
            data_dir=self.data_dir,
            live_runner=hung_runner,
        )
        self.assertEqual(res_hung.status, gate.CheckStatus.FAIL)
        self.assertIn("forced termination", res_hung.summary)

        def early_crash_runner(_cmd, _dur, _grace, _native):
            with self.log_path.open("a", encoding="utf-8") as fh:
                for line in healthy_live_log_lines(lane="Native AOT"):
                    fh.write(line + "\n")
            (self.cache_dir / "crashed.json").write_text(
                json.dumps({
                    "schema": "fn64.aot-crash.v1",
                    "executable_sha256": "d" * 64,
                    "timing_revision": "v1",
                    "engine_revision": self.rev,
                    "reason": "crashed twice early",
                }),
                encoding="utf-8",
            )
            return gate.LiveSessionOutcome(0, "", "", 0.5, [], early_exit=True)

        res_early = gate.run_inapp_aot_handoff_check(
            self.exe,
            self.rom,
            expected_rev=self.rev[:12],
            data_dir=self.data_dir,
            live_runner=early_crash_runner,
        )
        self.assertEqual(res_early.status, gate.CheckStatus.FAIL)
        self.assertTrue(res_early.metrics["crashed_json_present"])
        joined = "\n".join(res_early.details)
        self.assertIn("exited prematurely", joined)
        self.assertIn("crashed.json present", joined)

    def test_compute_rom_sha256_normalizes_v64_and_n64_to_z64(self):
        z64 = b"\x80\x37\x12\x40\x11\x22\x33\x44"
        v64 = b"\x37\x80\x40\x12\x22\x11\x44\x33"
        n64 = b"\x40\x12\x37\x80\x44\x33\x22\x11"
        p_z64 = self.root / "norm.z64"
        p_v64 = self.root / "norm.v64"
        p_n64 = self.root / "norm.n64"
        p_z64.write_bytes(z64)
        p_v64.write_bytes(v64)
        p_n64.write_bytes(n64)
        expected = hashlib.sha256(z64).hexdigest()
        self.assertEqual(gate.compute_rom_sha256(p_z64), expected)
        self.assertEqual(gate.compute_rom_sha256(p_v64), expected)
        self.assertEqual(gate.compute_rom_sha256(p_n64), expected)


class EndToEndGateOrchestrationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.exe = self.root / "fn64.exe"
        self.exe.write_bytes(build_synthetic_pe())
        self.rom_a = self.root / "Sample Game 01 (USA) [!].z64"
        self.rom_a.write_bytes(b"\x80\x37\x12\x40" + b"\x11" * 60)
        self.rom_b = self.root / "Sample Game 02 (USA).z64"
        self.rom_b.write_bytes(b"\x80\x37\x12\x40" + b"\x22" * 60)
        self.data_dir = self.root / "data"
        self.data_dir.mkdir()
        self.log_path = self.data_dir / "fn64.log"

    def _seed_aot_cache(self, rom_path: Path, rev: str) -> tuple[str, Path]:
        sha = hashlib.sha256(rom_path.read_bytes()).hexdigest()
        cdir = self.data_dir / "aot-cache" / sha
        cdir.mkdir(parents=True, exist_ok=True)
        exe_out = cdir / f"fn64-{sha}.exe"
        exe_out.write_bytes(b"MZ")
        (cdir / f"fn64-{sha}.json").write_text(
            json.dumps({
                "schema": "fn64.aot-receipt.v1",
                "timing_revision": "v1",
                "engine_revision": rev,
                "executable_sha256": "e" * 64,
                "build_secs": 5.5,
            }),
            encoding="utf-8",
        )
        return sha, exe_out

    def test_full_gate_passes_and_writes_json_report(self):
        full_rev = "53b52889c54ef4df11b0f464cf95624d7428c5d9"
        report_file = self.root / "out" / "gate-report.json"

        def cmd_runner(cmd, _timeout):
            if "doctor" in cmd:
                return gate.CommandResult(
                    0, json.dumps(healthy_doctor_payload(full_rev)), "", 0.08
                )
            if "recompile" in cmd:
                rom_arg = Path(cmd[cmd.index("recompile") + 1])
                sha, exe_out = self._seed_aot_cache(rom_arg, full_rev)
                return gate.CommandResult(
                    0,
                    json.dumps({
                        "built": 1,
                        "resumed": 0,
                        "duplicates": 0,
                        "failed": 0,
                        "results": [
                            {
                                "status": "built",
                                "output": str(exe_out),
                                "functions": 250,
                                "native_percent": 91.0,
                                "sha256": sha,
                                "source": str(rom_arg),
                            }
                        ],
                    }),
                    "",
                    5.5,
                )
            raise AssertionError(f"unexpected cmd: {cmd}")

        def live_runner(cmd, _dur, _grace, _native):
            rom_arg = (
                cmd[cmd.index("--rom") + 1]
                if "--rom" in cmd
                else cmd[cmd.index("play") + 1]
            )
            title = (
                "Sample Game 01"
                if Path(rom_arg).name == self.rom_a.name
                else "Sample Game 02"
            )
            with self.log_path.open("a", encoding="utf-8") as fh:
                for line in healthy_live_log_lines(p95_ms=7.80):
                    fh.write(line + "\n")
            return gate.LiveSessionOutcome(0, "", "", 1.2, [title])

        parser = gate.build_arg_parser()
        args = parser.parse_args([
            "--exe", str(self.exe),
            "--expected-rev", full_rev[:12],
            "--rom", str(self.rom_a),
            "--rom", str(self.rom_b),
            "--expect-title", f"{self.rom_a.name}=Sample Game 01",
            "--expect-title", f"{self.rom_b.stem}=Sample Game 02",
            "--data-dir", str(self.data_dir),
            "--duration-s", "1",
            "--handoff-duration-s", "1",
            "--json",
            "--report-out", str(report_file),
        ])
        report = gate.run_gate(
            args,
            command_runner=cmd_runner,
            live_runner=live_runner,
        )
        self.assertEqual(report.overall, gate.CheckStatus.PASS)
        self.assertEqual(report.counts, {"pass": 8, "fail": 0, "skip": 0, "total": 8})
        human = gate.format_human_report(report)
        self.assertIn("PASS", human)
        self.assertIn("pe_icon", human)
        self.assertIn("doctor", human)
        self.assertIn("native_compile", human)
        self.assertIn("live_boot", human)
        self.assertIn("inapp_aot_handoff", human)

        # Also test main() CLI exit code 0 and --report-out creation.
        stdout_buf = io.StringIO()
        with (
            patch.object(gate, "default_command_runner", side_effect=cmd_runner),
            patch.object(gate, "default_live_session_runner", side_effect=live_runner),
            patch("sys.stdout", stdout_buf),
        ):
            rc = gate.main([
                "--exe", str(self.exe),
                "--expected-rev", full_rev[:12],
                "--rom", str(self.rom_a),
                "--expect-title", "Sample Game 01",
                "--data-dir", str(self.data_dir),
                "--json",
                "--report-out", str(report_file),
            ])
        self.assertEqual(rc, 0)
        written = json.loads(report_file.read_text(encoding="ascii"))
        self.assertEqual(written["overall"], "PASS")
        self.assertEqual(json.loads(stdout_buf.getvalue())["schema"], gate.SCHEMA_VERSION)

    def test_skip_live_boot_headless_ci_and_nonzero_exit_on_failure(self):
        full_rev = "53b52889c54ef4df11b0f464cf95624d7428c5d9"

        def cmd_runner(cmd, _timeout):
            if "doctor" in cmd:
                return gate.CommandResult(
                    0, json.dumps(healthy_doctor_payload(full_rev)), "", 0.05
                )
            rom_arg = Path(cmd[cmd.index("recompile") + 1])
            sha, exe_out = self._seed_aot_cache(rom_arg, full_rev)
            return gate.CommandResult(
                0,
                json.dumps({
                    "built": 1,
                    "resumed": 0,
                    "duplicates": 0,
                    "failed": 0,
                    "results": [
                        {
                            "status": "built",
                            "output": str(exe_out),
                            "functions": 100,
                            "native_percent": 82.0,
                            "sha256": sha,
                        }
                    ],
                }),
                "",
                2.0,
            )

        parser = gate.build_arg_parser()
        args = parser.parse_args([
            "--exe", str(self.exe),
            "--rom", str(self.rom_a),
            "--data-dir", str(self.data_dir),
            "--skip-live-boot",
        ])
        report = gate.run_gate(args, command_runner=cmd_runner)
        self.assertEqual(report.overall, gate.CheckStatus.PASS)
        self.assertEqual(report.counts["skip"], 1)
        by_id = {c.check_id: c for c in report.checks}
        self.assertEqual(by_id["live_boot"].status, gate.CheckStatus.SKIP)
        self.assertEqual(by_id["inapp_aot_handoff"].status, gate.CheckStatus.PASS)
        self.assertFalse(by_id["inapp_aot_handoff"].metrics["relaunch_executed"])

        # Verify non-zero exit when any check fails (e.g. wrong expected-rev).
        stdout_buf = io.StringIO()
        with (
            patch.object(gate, "default_command_runner", side_effect=cmd_runner),
            patch("sys.stdout", stdout_buf),
        ):
            rc = gate.main([
                "--exe", str(self.exe),
                "--expected-rev", "deadbeef1234",
                "--rom", str(self.rom_a),
                "--data-dir", str(self.data_dir),
                "--skip-live-boot",
            ])
        self.assertEqual(rc, 1)
        self.assertIn("FAIL", stdout_buf.getvalue())

    def test_unmatched_expect_title_fails_loudly_with_exit_2(self):
        stderr_buf = io.StringIO()
        with patch("sys.stderr", stderr_buf):
            rc = gate.main([
                "--exe", str(self.exe),
                "--rom", str(self.rom_a),
                "--expect-title", "nonexistent.z64=Some Title",
                "--skip-live-boot",
            ])
        self.assertEqual(rc, 2)
        self.assertIn("did not match", stderr_buf.getvalue())

    def test_failed_compile_skips_live_boot_for_that_rom_only(self):
        full_rev = "53b52889c54ef4df11b0f464cf95624d7428c5d9"
        booted_roms: list[str] = []

        def cmd_runner(cmd, _timeout):
            if "doctor" in cmd:
                return gate.CommandResult(
                    0, json.dumps(healthy_doctor_payload(full_rev)), "", 0.05
                )
            rom_arg = Path(cmd[cmd.index("recompile") + 1])
            if rom_arg.name == self.rom_a.name:
                return gate.CommandResult(
                    1, json.dumps({"error": "failed rom a"}), "", 1.0
                )
            sha, exe_out = self._seed_aot_cache(rom_arg, full_rev)
            return gate.CommandResult(
                0,
                json.dumps({
                    "built": 1,
                    "resumed": 0,
                    "duplicates": 0,
                    "failed": 0,
                    "results": [
                        {
                            "status": "built",
                            "output": str(exe_out),
                            "functions": 200,
                            "native_percent": 90.0,
                            "sha256": sha,
                        }
                    ],
                }),
                "",
                2.0,
            )

        def live_runner(cmd, _dur, _grace, _native):
            rom_arg = (
                cmd[cmd.index("--rom") + 1]
                if "--rom" in cmd
                else cmd[cmd.index("play") + 1]
            )
            booted_roms.append(Path(rom_arg).name)
            with self.log_path.open("a", encoding="utf-8") as fh:
                for line in healthy_live_log_lines(p95_ms=7.0):
                    fh.write(line + "\n")
            return gate.LiveSessionOutcome(0, "", "", 1.0, [])

        parser = gate.build_arg_parser()
        args = parser.parse_args([
            "--exe", str(self.exe),
            "--rom", str(self.rom_a),
            "--rom", str(self.rom_b),
            "--data-dir", str(self.data_dir),
        ])
        report = gate.run_gate(args, command_runner=cmd_runner, live_runner=live_runner)
        self.assertEqual(report.overall, gate.CheckStatus.FAIL)
        self.assertEqual(booted_roms, [self.rom_b.name, self.rom_b.name])
        live_checks = [c for c in report.checks if c.check_id == "live_boot"]
        self.assertEqual(live_checks[0].status, gate.CheckStatus.SKIP)
        self.assertEqual(live_checks[1].status, gate.CheckStatus.PASS)
        handoff_checks = [c for c in report.checks if c.check_id == "inapp_aot_handoff"]
        self.assertEqual(handoff_checks[0].status, gate.CheckStatus.SKIP)
        self.assertEqual(handoff_checks[1].status, gate.CheckStatus.PASS)


if __name__ == "__main__":
    unittest.main()
