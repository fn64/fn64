#!/usr/bin/env python3
"""Run focused Rust safety checks. Requires nightly with rust-src and Miri.

--list (or --dry-run) resolves the exact selectors on the pinned toolchain
without running tests. Live modes additionally check the instrumented test
lists and results. --self-test runs without Rust or network access.
"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
SUITES = {
    "miri": {
        "fn64-runtime": (
            "rdram::tests::raw_abi_pointer_agrees_with_bounded_views",
            "rom::tests::process_dma_memory_preflights_complete_ranges_before_access",
            "rom::tests::process_dma_memory_maps_lanes_and_reports_only_after_commit",
        ),
        "fn64-abi": (
            "rdram_view::tests::the_view_reads_the_same_bytes_the_open_coded_form_did",
        ),
        "fn64-audio": (
            "rsp::recomp::runtime::tests::temporal_rdram_history_reconstructs_overlapping_dma_rows_in_reverse",
        ),
    },
    "tsan": {
        "fn64-audio": (
            "tests::producer_callback_race_cannot_become_contention_silence",
            "tests::concurrent_delivery_and_overflow_conserve_every_sample_once",
            "tests::concurrent_audio_buffer_publishers_sequence_in_retained_queue_order",
        ),
        "fn64-render-wgpu": (
            "targets::raw_triangle::band_pool::tests::concurrent_callers_hammer_one_pool_without_deadlock",
            "targets::raw_triangle::band_pool::tests::parked_workers_wake_for_single_and_multi_helper_jobs",
            "targets::raw_triangle::band_pool::tests::drain_does_not_wait_for_occupied_helpers",
        ),
    },
    "asan": {
        "fn64-abi": (
            "si::tests::os_cont_get_read_data_writes_swizzled_input_into_pad_array",
            "si::tests::motor_init_start_and_stop_share_the_configured_accessory_state",
            "save::tests::long_write_and_read_round_trip_logical_guest_bytes",
            "debug::tests::printf_and_rdb_preserve_exact_guest_bytes_and_packet_type",
            "pfs::tests::pfs_full_guest_lifecycle_round_trips_metadata_and_data",
            "si::span_tests::controller_outputs_admit_only_complete_prefixes",
            "si::span_tests::init_checks_both_outputs_before_starting_si",
            "si::span_tests::motor_record_requires_twelve_aligned_bytes",
            "si::span_tests::raw_si_rejects_short_block_with_and_without_probe",
            "save::tests::eeprom_checks_complete_spans_before_waiting",
            "debug::tests::debug_buffers_reject_short_spans_and_drop_log_overflow",
            "debug::tests::empty_debug_packets_are_bounded_and_ignore_the_pointer",
            "debug::tests::chatty_printf_survives_past_log_cap_without_drain",
            "save::tests::empty_eeprom_transfers_ignore_pointers_and_preserve_wait_semantics",
            "pfs::tests::pfs_validates_file_and_guest_extents_before_allocation",
        ),
    },
}


def check_list(output: str, names: tuple[str, ...]) -> None:
    listed = output.splitlines()
    if not names or len(set(names)) != len(names):
        raise ValueError("empty or duplicate selector set")
    for name in names:
        count = listed.count(f"{name}: test")
        if count != 1:
            raise ValueError(f"expected exactly one test for {name!r}, found {count}")


def check_result(output: str, names: tuple[str, ...]) -> None:
    counts = re.findall(r"^test result: ok\. (\d+) passed; 0 failed; 0 ignored;", output, re.M)
    if counts != [str(len(names))]:
        raise ValueError(f"expected {len(names)} passing tests and none ignored, got {counts}")


def run(command: list[str], env: dict[str, str]) -> str:
    print("+", shlex.join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=env, text=True, stdout=subprocess.PIPE)
    if result.returncode:
        print(result.stdout, file=sys.stderr)
        result.check_returncode()
    return result.stdout


def sanitize_env(base_env: dict[str, str], mode: str, target: str | None = None) -> dict[str, str]:
    env = base_env.copy()
    # Scrub inherited override vars so external settings (e.g. TSAN_OPTIONS=exitcode=0)
    # cannot silently weaken sanitizer or Miri failure enforcement.
    for key in ("ASAN_OPTIONS", "TSAN_OPTIONS", "MIRIFLAGS", "CARGO_ENCODED_RUSTFLAGS"):
        env.pop(key, None)
    if mode == "tsan":
        env["TSAN_OPTIONS"] = "halt_on_error=1:exitcode=66"
    elif mode == "asan":
        env["ASAN_OPTIONS"] = "halt_on_error=1:exitcode=66"
    if mode in ("asan", "tsan"):
        sanitizer = {"asan": "address", "tsan": "thread"}[mode]
        env["RUSTFLAGS"] = f"-Zsanitizer={sanitizer}"
        if mode == "asan" and target and target.endswith("-apple-darwin"):
            # Mach-O ld rejects ASan global redzones inside __DATA,__mod_init_func
            # (profile::ARM_BEFORE_MAIN); heap and stack redzones stay active.
            env["RUSTFLAGS"] += " -C llvm-args=-asan-globals=0"
    elif mode == "miri":
        env.pop("RUSTFLAGS", None)
    return env


def check_suite(mode: str, package: str, names: tuple[str, ...], dry_run: bool) -> None:
    if dry_run:
        env = os.environ.copy()
        command = ["cargo", "test"]
    elif mode == "miri":
        env = sanitize_env(os.environ, mode)
        command = ["cargo", "+nightly", "miri", "test"]
    else:
        host = run(["rustc", "+nightly", "-vV"], os.environ.copy())
        target = next(line.removeprefix("host: ") for line in host.splitlines() if line.startswith("host: "))
        env = sanitize_env(os.environ, mode, target)
        command = ["cargo", "+nightly", "test", "-Zbuild-std", "--target", target]
    if not dry_run:
        # Nightly 1.99 denies a cfg_aliases expansion in the vendored wgpu-hal
        # build script. Limit this exception to host tools, never guest tests.
        command += ["-Zhost-config", "-Ztarget-applies-to-host", "--config",
                    'host.rustflags=["-Asemicolon_in_expressions_from_macros"]']
    command += ["--locked", "-p", package, "--lib", "--", "--exact", *names]
    check_list(run([*command, "--list"], env), names)
    print(f"{mode} {package}: resolved {len(names)} exact tests", flush=True)
    if not dry_run:
        output = run([*command, "--test-threads=1"], env)
        print(output, flush=True)
        check_result(output, names)


def self_test() -> None:
    names = ("a::case", "b::case")
    listed = "a::case: test\nb::case: test\n"
    summary = "test result: ok. 2 passed; 0 failed; 0 ignored; 2 filtered out"
    check_list(listed, names)
    check_result(summary, names)
    invalid = [
        (check_list, "", names),
        (check_list, listed, ("case",)),
        (check_list, listed, ("a::case", "typo")),
        (check_list, listed, names * 2),
        (check_list, listed * 2, names),
        (check_list, listed.replace("test", "benchmark"), names),
        (check_result, summary.replace("2 passed", "0 passed"), names),
        (check_result, summary.replace("0 ignored", "1 ignored"), names),
    ]
    for check, output, selectors in invalid:
        try:
            check(output, selectors)
        except ValueError:
            continue
        raise AssertionError(f"accepted invalid {check.__name__} input {output!r}")
    hostile = {
        "ASAN_OPTIONS": "exitcode=0:halt_on_error=0",
        "TSAN_OPTIONS": "exitcode=0:halt_on_error=0",
        "MIRIFLAGS": "-Zmiri-disable-isolation",
        "CARGO_ENCODED_RUSTFLAGS": "-Cdebuginfo=0",
        "RUSTFLAGS": "-Copt-level=0",
    }
    miri_env = sanitize_env(hostile, "miri")
    for key in ("ASAN_OPTIONS", "TSAN_OPTIONS", "MIRIFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS"):
        assert key not in miri_env, f"miri leaked {key}"
    tsan_env = sanitize_env(hostile, "tsan", "aarch64-apple-darwin")
    assert tsan_env["TSAN_OPTIONS"] == "halt_on_error=1:exitcode=66"
    for key in ("ASAN_OPTIONS", "MIRIFLAGS", "CARGO_ENCODED_RUSTFLAGS"):
        assert key not in tsan_env, f"tsan leaked {key}"
    asan_env = sanitize_env(hostile, "asan", "aarch64-apple-darwin")
    assert asan_env["ASAN_OPTIONS"] == "halt_on_error=1:exitcode=66"
    for key in ("TSAN_OPTIONS", "MIRIFLAGS", "CARGO_ENCODED_RUSTFLAGS"):
        assert key not in asan_env, f"asan leaked {key}"
    print(f"sanitizer self-test passed (2 positive, {len(invalid)} negative, 3 env-scrubbing cases)")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=[*SUITES, "all"], default="all")
    parser.add_argument("--list", "--dry-run", action="store_true", dest="dry_run")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return 0
    failures = 0
    for mode, suites in SUITES.items():
        if args.mode not in ("all", mode):
            continue
        for package, names in suites.items():
            try:
                check_suite(mode, package, names, args.dry_run)
            except (OSError, subprocess.CalledProcessError, ValueError) as error:
                print(f"{mode} {package}: {error}", file=sys.stderr)
                failures += 1
    return int(failures != 0)


if __name__ == "__main__":
    sys.exit(main())
