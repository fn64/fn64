"""Unit tests for the Stage D verdict: python3 -m unittest tools/stage-d/test_stage_d.py"""

import argparse
import contextlib
import hashlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import save_manifest  # noqa: E402
import stage_d  # noqa: E402

CRIT = stage_d.load_criteria()
FPS = stage_d.FPS
N = CRIT["driven_s"] * FPS


def run(frames, polls=None, holds=(), mute=None, crash=None, audio=None, timed_out=False):
    n = len(frames)
    secs = n // FPS
    return {
        "schema": stage_d.RUN_SCHEMA,
        "mute_from": mute,
        "timed_out": timed_out,
        "crash": crash,
        "trace": {
            "frame": list(frames),
            "polls": list(polls) if polls is not None else [1] * n,
            "flags": [3] * n,
            "holds": [dict(h) for h in holds],
            "ai_buffers": list(range(secs)),
            "audio_nonzero": audio if audio is not None else [s * 100 for s in range(secs)],
            "snaps": [],
        },
    }


def hold(f, to=None, reads=3, buttons=0x1000):
    return {"from": f, "to": to or f + 6, "buttons": buttons, "stick": [0, 0], "reason": "waiting", "reads": reads}


def animated(n, salt=""):
    return [f"{salt}{f:x}" for f in range(n)]


def press_schedule(start, end, every):
    return [hold(f) for f in range(start, end, every)]


class Verdicts(unittest.TestCase):
    def full_play(self):
        """Driven run that responds to every press from 5 s on, gameplay-like motion."""
        holds = press_schedule(300, N, 120)
        driven = run(animated(N), holds=holds)
        control = run(animated(CRIT["d1_horizon_s"] * FPS)[:300] + ["ctl"] * (CRIT["d1_horizon_s"] * FPS - 300),
                      holds=holds, mute=0)
        p = CRIT["probe_at_s"] * FPS
        probe_len = (CRIT["probe_at_s"] + CRIT["probe_len_s"]) * FPS
        first_after = min(h["from"] for h in holds if h["from"] >= p)
        probe = run(animated(first_after) + ["frozen"] * (probe_len - first_after), holds=holds, mute=p)
        return driven, control, probe

    def test_full_play_is_d2(self):
        v = stage_d.verdict(*self.full_play(), CRIT)
        self.assertTrue(v["d0"] and v["d1"] and v["d2"], v)
        self.assertEqual(v["d1_detail"]["divergence"], 300)

    def test_prefix_mismatch_is_nondeterministic_not_d1(self):
        driven, control, probe = self.full_play()
        control["trace"]["frame"][10] = "other"
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v["d1"])
        self.assertEqual(v["blocker"], "nondeterministic")

    def test_never_polled(self):
        v = stage_d.verdict(run(animated(N), polls=[0] * N), None, None, CRIT)
        self.assertEqual(v["blocker"], "never_polled")
        self.assertTrue(v["d0"])

    def test_input_ignored(self):
        holds = press_schedule(300, N, 120)
        driven = run(animated(N), holds=holds)
        control = run(animated(CRIT["d1_horizon_s"] * FPS), holds=holds, mute=0)
        v = stage_d.verdict(driven, control, None, CRIT)
        self.assertEqual(v["blocker"], "input_ignored")

    def test_frozen_black_screen_is_stalled(self):
        holds = press_schedule(300, N, 120)
        frames = animated(120) + ["black"] * (N - 120)
        driven = run(frames, holds=holds)
        driven["trace"]["flags"] = [1] * 120 + [0] * (N - 120)
        control = run(frames[: CRIT["d1_horizon_s"] * FPS], holds=holds, mute=0)
        self.assertEqual(stage_d.verdict(driven, control, None, CRIT)["blocker"], "stalled_black")

    def test_slow_response_is_not_d1(self):
        holds = [hold(300)]
        h = CRIT["d1_horizon_s"] * FPS
        late = 300 + CRIT["response_window_s"] * FPS + 1
        driven = run(animated(N), holds=holds)
        control = run(animated(late) + ["x"] * (h - late), holds=holds, mute=0)
        v = stage_d.verdict(driven, control, None, CRIT)
        self.assertFalse(v["d1"])
        self.assertEqual(v["blocker"], "late_response")

    def test_crash_after_d1_blocks_d2(self):
        driven, control, probe = self.full_play()
        cut = 100 * FPS
        for k in ("frame", "polls"):
            driven["trace"][k] = driven["trace"][k][:cut]
        driven["crash"] = {"location": "/abs/fn64/crates/fn64-abi/src/x.rs:12:5", "message": "boom", "field": cut}
        v = stage_d.verdict(driven, control, None, CRIT)
        self.assertTrue(v["d1"])
        self.assertFalse(v["d2"])
        self.assertEqual(v["blocker"], "late_crash:crates/fn64-abi/src/x.rs:12")

    def test_static_late_screen_and_silence_block_d2(self):
        driven, control, probe = self.full_play()
        lo = N - CRIT["late_window_s"] * FPS
        driven["trace"]["frame"][lo:] = ["menu"] * (N - lo)
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertIn("static_screen", v["d2_failed"])
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = [0] * (N // FPS)
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertEqual(v["d2_failed"], ["audio_silent"])
        self.assertEqual(stage_d.summarize({"x": v})["d2_except_audio"], 1)

    def test_attract_late_window_ignores_input(self):
        driven, control, _ = self.full_play()
        p = CRIT["probe_at_s"] * FPS
        probe = run(animated(p + CRIT["probe_len_s"] * FPS), holds=driven["trace"]["holds"], mute=p)
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertEqual(v["blocker"], "late_input_ignored")

    def test_muted_holds_are_not_delivered(self):
        r = run(animated(600), holds=[hold(100), hold(400)], mute=300)
        self.assertEqual([d.field for d in stage_d.delivered_presses(r)], [100])

    def test_hold_spanning_probe_point_counts_from_the_mute_field(self):
        driven, control, _ = self.full_play()
        p = CRIT["probe_at_s"] * FPS
        holds = [h for h in driven["trace"]["holds"] if h["to"] <= p - 10]
        holds.append(hold(p - 30, to=p + 90))
        driven["trace"]["holds"] = holds
        probe = run(animated(p + 5) + ["still"] * (CRIT["probe_len_s"] * FPS - 5), holds=holds, mute=p)
        r = stage_d.responds(driven, probe, p, CRIT)
        self.assertEqual(r["verdict"], "responds", r)
        self.assertEqual(r["first_delivered"], p)

    def test_failed_control_is_not_input_ignored(self):
        holds = press_schedule(300, N, 120)
        driven = run(animated(N), holds=holds)
        aborted = {"schema": stage_d.RUN_SCHEMA, "crash": {"location": "exit:-6", "message": "", "field": None}}
        self.assertEqual(stage_d.verdict(driven, aborted, None, CRIT)["blocker"], "crash:exit:-6")
        short = run(animated(200), holds=holds, mute=0, timed_out=True)
        self.assertEqual(stage_d.verdict(driven, short, None, CRIT)["blocker"], "timeout")

    def test_wall_timeout_record_is_timeout(self):
        v = stage_d.verdict({"timed_out": True, "crash": None, "wall_timeout": True}, None, None, CRIT)
        self.assertEqual(v["blocker"], "timeout")

    def test_short_clean_run_is_not_d2(self):
        driven, control, probe = self.full_play()
        cut = N - FPS
        for k in ("frame", "polls"):
            driven["trace"][k] = driven["trace"][k][:cut]
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v["d2"])
        self.assertEqual(v["blocker"], "short_run")

    def test_aborted_record_reports_crash(self):
        v = stage_d.verdict({"crash": {"location": "exit:-10", "message": "", "field": None}}, None, None, CRIT)
        self.assertEqual(v["blocker"], "crash:exit:-10")

    def test_late_probe_post_response_window_passes_mid_window_press(self):
        driven, control, _ = self.full_play()
        p = CRIT["probe_at_s"] * FPS
        probe_end = (CRIT["probe_at_s"] + CRIT["probe_len_s"]) * FPS
        # Effective response arrives 16.5s into the 20s probe window (only 210 fields left),
        # so full-window fraction would be 0.175 < 0.50, but post-response is 210/210 = 1.0.
        div = p + 990
        probe = run(animated(div) + ["muted"] * (probe_end - div), holds=driven["trace"]["holds"], mute=p)
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertTrue(v["d2"], v)
        self.assertEqual(v["probe_detail"]["divergent_fields"], probe_end - div)
        self.assertEqual(v["probe_detail"]["post_divergence_fields"], probe_end - div)
        self.assertEqual(v["probe_detail"]["divergence_fraction"], 1.0)

    def test_late_probe_rejects_short_tail_blip_and_sparse_glitches(self):
        driven, control, _ = self.full_play()
        p = CRIT["probe_at_s"] * FPS
        probe_end = (CRIT["probe_at_s"] + CRIT["probe_len_s"]) * FPS
        # 15-field blip right before probe_end: 15/15 = 1.0 fraction, but below min divergent fields.
        div = probe_end - 15
        probe_tail = run(animated(div) + ["muted"] * 15, holds=driven["trace"]["holds"], mute=p)
        v_tail = stage_d.verdict(driven, control, probe_tail, CRIT)
        self.assertFalse(v_tail["d2"])
        self.assertEqual(v_tail["blocker"], "late_input_ignored")

        # Sparse 4-field flash mid-window: both below min fields and below post-response fraction.
        frames = list(driven["trace"]["frame"][:probe_end])
        for offset in (250, 251, 252, 900):
            frames[p + offset] = f"glitch-{offset}"
        probe_glitch = run(frames, holds=driven["trace"]["holds"], mute=p)
        v_glitch = stage_d.verdict(driven, control, probe_glitch, CRIT)
        self.assertFalse(v_glitch["d2"])
        self.assertEqual(v_glitch["blocker"], "late_input_ignored")

    def test_cyclic_live_scene_passes_static_screen(self):
        driven, control, probe = self.full_play()
        lo = N - CRIT["late_window_s"] * FPS
        # 30 Hz scene cycling through 360 unique frames: distinct_fraction = 0.10 (< 0.20),
        # nonblank change_fraction = 0.50 (>= 0.10), distinct >= cyclic_distinct_fraction (0.05).
        cycle = []
        flags = []
        for i in range(N - lo):
            frame_idx = (i // 2) % 360
            cycle.append(f"cyc-{frame_idx}")
            flags.append(3 if i % 2 == 0 else 2)
        driven["trace"]["frame"][lo:] = cycle
        driven["trace"]["flags"][lo:] = flags
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertTrue(v["d2"], v)
        self.assertAlmostEqual(v["late"]["distinct_fraction"], 0.1, places=3)
        self.assertGreaterEqual(v["late"]["change_fraction"], 0.49)

    def test_blinking_prompt_and_blank_or_late_freezes_fail_static_screen(self):
        # 1. Negative control: blank freeze (uniq=1, changes=0, nonblank=0) despite responsive probe.
        driven, control, probe = self.full_play()
        lo = N - CRIT["late_window_s"] * FPS
        driven["trace"]["frame"][lo:] = ["black"] * (N - lo)
        driven["trace"]["flags"][lo:] = [0] * (N - lo)
        v_blank = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_blank["d2"])
        self.assertEqual(v_blank["blocker"], "static_screen")

        # 2. High-rate blinking 10-frame prompt: high change_fraction but tiny distinct_fraction.
        driven, control, probe = self.full_play()
        driven["trace"]["frame"][lo:] = [f"blink-{i % 10}" for i in range(N - lo)]
        driven["trace"]["flags"][lo:] = [3] * (N - lo)
        v_blink = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_blink["d2"])
        self.assertEqual(v_blink["blocker"], "static_screen")

        # 3. Late black freeze after 7s of live frames: nonblank_fraction low + stalled_black.
        driven, control, probe = self.full_play()
        freeze_at = lo + 400
        driven["trace"]["frame"][freeze_at:] = ["black"] * (N - freeze_at)
        driven["trace"]["flags"][freeze_at:] = [0] * (N - freeze_at)
        v_late_black = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_late_black["d2"])
        self.assertEqual(v_late_black["blocker"], "static_screen")

        # 4. Late non-blank freeze for final 35s (> stall_s=30s) even with 1,500 earlier unique frames.
        driven, control, probe = self.full_play()
        freeze_at = N - (CRIT["stall_s"] + 5) * FPS
        driven["trace"]["frame"][freeze_at:] = ["hung"] * (N - freeze_at)
        driven["trace"]["flags"][freeze_at:] = [2] * (N - freeze_at)
        v_late_hang = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_late_hang["d2"])
        self.assertEqual(v_late_hang["blocker"], "static_screen")

    def test_exact_stall_window_terminal_freeze_fails_stalled_and_static_screen(self):
        # Active earlier animation followed by exactly stall_s * FPS (1,800) identical terminal
        # fields: flags[freeze_at] has bit 0 set from the transition INTO the frozen frame,
        # while all 1,799 subsequent tail fields have bit 0 clear.
        stall_fields = CRIT["stall_s"] * FPS
        self.assertEqual(stall_fields, 1800)

        driven, control, probe = self.full_play()
        freeze_at = N - stall_fields
        driven["trace"]["frame"][freeze_at:] = ["hung"] * stall_fields
        driven["trace"]["flags"][freeze_at] = 3
        driven["trace"]["flags"][freeze_at + 1:] = [2] * (stall_fields - 1)
        self.assertEqual(stage_d.stall_of(driven, CRIT), "stalled")
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v["d2"])
        self.assertEqual(v["blocker"], "static_screen")
        self.assertIn("static_screen", v["d2_failed"])

        # Same exact 1,800-field terminal freeze on a black/uniform frame reports stalled_black.
        driven_black, _, _ = self.full_play()
        driven_black["trace"]["frame"][freeze_at:] = ["black"] * stall_fields
        driven_black["trace"]["flags"][freeze_at] = 1
        driven_black["trace"]["flags"][freeze_at + 1:] = [0] * (stall_fields - 1)
        self.assertEqual(stage_d.stall_of(driven_black, CRIT), "stalled_black")

        # 1,799 identical terminal fields still has one transition strictly inside the 1,800-field tail.
        driven_short, _, _ = self.full_play()
        short_freeze_at = N - (stall_fields - 1)
        driven_short["trace"]["frame"][short_freeze_at:] = ["hung"] * (stall_fields - 1)
        driven_short["trace"]["flags"][short_freeze_at] = 3
        driven_short["trace"]["flags"][short_freeze_at + 1:] = [2] * (stall_fields - 2)
        self.assertIsNone(stage_d.stall_of(driven_short, CRIT))

    def test_failed_or_truncated_probe_after_divergence_fails_d2(self):
        driven, control, _ = self.full_play()
        p = CRIT["probe_at_s"] * FPS
        probe_end = (CRIT["probe_at_s"] + CRIT["probe_len_s"]) * FPS
        first_after = min(h["from"] for h in driven["trace"]["holds"] if h["from"] >= p)
        div_len = CRIT["probe_min_divergent_fields"]

        # 1. Probe diverges for 30 fields then crashes early before probe_end.
        crash_frames = animated(first_after) + ["muted"] * div_len
        probe_crash = run(
            crash_frames,
            holds=driven["trace"]["holds"],
            mute=p,
            crash={"location": "/abs/fn64/crates/fn64-abi/src/x.rs:42:1", "message": "boom", "field": len(crash_frames)},
        )
        v_crash = stage_d.verdict(driven, control, probe_crash, CRIT)
        self.assertFalse(v_crash["d2"], v_crash)
        self.assertEqual(v_crash["probe_detail"]["verdict"], "muted_run_failed")
        self.assertEqual(v_crash["blocker"], "probe_crash:crates/fn64-abi/src/x.rs:42")

        # 2. Probe diverges for 30 fields then times out early.
        probe_timeout = run(crash_frames, holds=driven["trace"]["holds"], mute=p, timed_out=True)
        v_timeout = stage_d.verdict(driven, control, probe_timeout, CRIT)
        self.assertFalse(v_timeout["d2"], v_timeout)
        self.assertEqual(v_timeout["probe_detail"]["verdict"], "muted_run_failed")
        self.assertEqual(v_timeout["blocker"], "probe_timeout")

        # 3. Cleanly truncated probe shorter than probe_end even after >= 30 divergent fields.
        probe_short = run(crash_frames, holds=driven["trace"]["holds"], mute=p)
        v_short = stage_d.verdict(driven, control, probe_short, CRIT)
        self.assertFalse(v_short["d2"], v_short)
        self.assertEqual(v_short["probe_detail"]["verdict"], "muted_run_failed")
        self.assertEqual(v_short["blocker"], "probe_timeout")

        # 4. Probe extending past probe_end is capped cleanly at probe_end.
        probe_long = run(
            animated(first_after) + ["muted"] * (probe_end - first_after + 600),
            holds=driven["trace"]["holds"],
            mute=p,
        )
        v_long = stage_d.verdict(driven, control, probe_long, CRIT)
        self.assertTrue(v_long["d2"], v_long)
        self.assertEqual(v_long["probe_detail"]["post_divergence_fields"], probe_end - first_after)
        self.assertEqual(v_long["probe_detail"]["divergent_fields"], probe_end - first_after)

        # Divergence occurring only AFTER probe_end does not count as a probe response.
        probe_after = run(animated(probe_end) + ["late"] * 600, holds=driven["trace"]["holds"], mute=p)
        v_after = stage_d.verdict(driven, control, probe_after, CRIT)
        self.assertFalse(v_after["d2"], v_after)
        self.assertEqual(v_after["probe_detail"]["verdict"], "no_divergence")
        self.assertEqual(v_after["probe_detail"]["compared_to"], probe_end)
        self.assertEqual(v_after["blocker"], "late_input_ignored")

    def test_negative_control_polling_stopped_stall_still_fails(self):
        driven, control, _ = self.full_play()
        p = CRIT["probe_at_s"] * FPS
        probe_end = (CRIT["probe_at_s"] + CRIT["probe_len_s"]) * FPS
        # Game freezes and stops polling right before the late probe window.
        driven["trace"]["polls"][p:] = [0] * (N - p)
        driven["trace"]["frame"][p:] = ["frozen"] * (N - p)
        driven["trace"]["flags"][p:] = [2] * (N - p)
        driven["trace"]["holds"] = [h for h in driven["trace"]["holds"] if h["to"] <= p]
        probe = run(driven["trace"]["frame"][:probe_end], polls=driven["trace"]["polls"][:probe_end],
                    holds=driven["trace"]["holds"], mute=p)
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v["d2"])
        self.assertEqual(v["probe_detail"]["verdict"], "no_delivered_input")
        self.assertEqual(v["blocker"], "late_input_ignored")
        self.assertIn("polling_stopped", v["d2_failed"])
        self.assertIn("static_screen", v["d2_failed"])


class Sites(unittest.TestCase):
    def test_normalize(self):
        self.assertEqual(
            stage_d.normalize_site("/Volumes/x/fn64/crates/fn64-abi/src/recompiled/execution.rs:1159:5"),
            "crates/fn64-abi/src/recompiled/execution.rs:1159",
        )
        self.assertEqual(stage_d.normalize_site("C:\\w\\crates\\a\\b.rs:3:1"), "crates/a/b.rs:3")
        self.assertIsNone(stage_d.normalize_site(None))


class RunSlotPrefix(unittest.TestCase):
    def test_wraps_capture_in_the_run_pool(self):
        prefix = stage_d.run_slot_prefix(candidates=(__file__,), env={})
        self.assertEqual(prefix[:5], ["node", __file__, "exec", "--pool", "run"])
        self.assertEqual(prefix[-1], "--")

    def test_opt_out_runs_directly(self):
        self.assertEqual(stage_d.run_slot_prefix(candidates=(__file__,), env={"FN64_RUN_SLOT": "off"}), [])

    def test_missing_cli_fails_loudly(self):
        with self.assertRaises(SystemExit):
            stage_d.run_slot_prefix(candidates=("/nonexistent/build-slot.mjs",), env={})

    def test_cli_override_comes_from_the_given_env(self):
        prefix = stage_d.run_slot_prefix(env={"FN64_RUN_SLOT_CLI": __file__})
        self.assertEqual(prefix[1], __file__)

    def test_pool_busy_leaves_no_record_for_resume(self):
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "driven"
            args = argparse.Namespace(policy=Path(tmp) / "p.toml", cap_secs=5, nice=10, ffmpeg=None,
                                      diag_census=False, run_slot=["sh", "-c", f"exit {stage_d.RUN_SLOT_BUSY_EXIT}"])
            got = stage_d.capture(args, stage_d.Gate(1, 1e9), Path(tmp) / "rom.z64", out_dir, 1.0, None, False)
            self.assertIsNone(got)
            self.assertFalse((out_dir / "run.json").exists())


class SaveManifest(unittest.TestCase):
    IMAGE = b"\x80\x37\x12\x40".ljust(0x3b, b"\0") + b"ZQ1E\x00"
    ROM = hashlib.sha256(IMAGE).hexdigest()

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.out = Path(tmp.name) / "out"
        self.out.mkdir()
        self.rom = Path(tmp.name) / "rom.z64"
        self.rom.write_bytes(self.IMAGE)
        self.manifest = self.write_manifest("m.json", "a", [
            {"code": "ZQ1", "region": 69, "revision": 0, "saves": [{"device": "eeprom", "bytes": 512}]}])
        self.manifest_id = hashlib.sha256(self.manifest.read_bytes()).hexdigest()

    def write_manifest(self, name, digit, rows=()):
        path = self.out.parent / name
        path.write_text(json.dumps({"schema": save_manifest.SCHEMA, "source_digest": digit * 64, "rows": list(rows)}))
        return path

    def capture(self, rc, manifest):
        """The command `capture` launched and its record, from a probe that writes none and exits `rc`."""
        args = argparse.Namespace(policy=Path("p.toml"), cap_secs=5, nice=10, ffmpeg=None, diag_census=False,
                                  run_slot=["sh", "-c", f"echo why >&2; exit {rc}"], save_manifest=manifest)
        with mock.patch.object(stage_d.subprocess, "Popen", wraps=stage_d.subprocess.Popen) as popen:
            run = stage_d.capture(args, stage_d.Gate(1, 1e9), Path("rom.z64"), self.out / f"{rc}-{manifest}", 1.0, None,
                                  False)
        return popen.call_args.args[0], run

    def test_flag_reaches_the_probe_only_when_given(self):
        neutral, _ = self.capture(3, None)
        declared, _ = self.capture(3, Path("m.json"))
        self.assertNotIn("--save-manifest", neutral)
        self.assertEqual(declared, neutral[:neutral.index("--out-dir") + 1] + [str(self.out / "3-m.json")]
                         + neutral[neutral.index("--out-dir") + 2:] + ["--save-manifest", "m.json"])

    def test_unmodeled_declaration_is_a_blocker_of_its_own(self):
        _, run = self.capture(stage_d.SAVE_REJECTED_EXIT, Path("m.json"))
        self.assertEqual(run[stage_d.SAVE_REJECTED], "why")
        self.assertEqual(stage_d.verdict(run, None, None, CRIT),
                         {"d0": False, "d1": False, "d2": False, "blocker": "save_manifest_rejected"})
        _, neutral = self.capture(stage_d.SAVE_REJECTED_EXIT, None)
        self.assertEqual(stage_d.verdict(neutral, None, None, CRIT)["blocker"], "crash:exit:6")

    def test_out_is_bound_to_one_manifest_or_to_none(self):
        self.assertIsNone(stage_d.bind_out(self.out, None))
        self.assertEqual(list(self.out.iterdir()), [], "a neutral run writes no binding")
        pin = stage_d.bind_out(self.out, self.manifest)
        self.assertEqual(pin.read_bytes(), self.manifest.read_bytes())
        self.assertEqual(stage_d.bind_out(self.out, self.manifest), pin)
        for other in (None, self.write_manifest("other.json", "b"), self.out / "absent.json"):
            with self.subTest(other=other), self.assertRaises(SystemExit):
                stage_d.bind_out(self.out, other)

    def test_a_neutral_out_or_a_bad_manifest_is_refused_before_anything_is_written(self):
        self.manifest.write_text("{}")
        with self.assertRaises(SystemExit):
            stage_d.bind_out(self.out, self.manifest)
        (self.out / "runs").mkdir()
        with self.assertRaises(SystemExit):
            stage_d.bind_out(self.out, self.write_manifest("m.json", "a"))
        utf16 = self.manifest.read_text().encode("utf-16")
        (self.out / "runs").rmdir()
        self.manifest.write_bytes(utf16)
        with self.assertRaises(SystemExit):
            stage_d.bind_out(self.out, self.manifest)
        self.assertFalse((self.out / stage_d.SAVE_MANIFEST_PIN).exists())

    def test_repeated_flag_is_refused(self):
        with contextlib.redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit):
            stage_d.main(["--out", str(self.out), "run", "--save-manifest", "a", "--save-manifest", "b"])
        self.assertIn("given twice", err.getvalue())

    def analyze(self, record):
        root = self.out / "runs" / self.ROM[:12] / "driven"
        root.mkdir(parents=True, exist_ok=True)
        (root / "run.json").write_text(json.dumps(record))
        (self.out / "selection.json").write_text(json.dumps({"roms": [{"sha256": self.ROM, "path": str(self.rom)}]}))
        with contextlib.redirect_stdout(io.StringIO()):
            stage_d.main(["--out", str(self.out), "analyze"])

    def record(self, **binding):
        return run(animated(FPS), polls=[0] * FPS) | {"rom_sha256": self.ROM, "save_binding": {
            "source_digest": "a" * 64, "manifest_digest": self.manifest_id, "input_digest": self.ROM, "matched_tuple": [[90, 81, 49], 69, 0],
            "neutral_profile": "SramBanked", "resolution_state": "declared", "effective_profile": "Eeprom4k"} | binding}

    def test_declared_results_never_use_the_neutral_file_names(self):
        stage_d.bind_out(self.out, self.manifest)
        self.analyze(self.record())
        self.assertFalse({"verdicts.json", "summary.json"} & {p.name for p in self.out.iterdir()})
        summary = json.loads((self.out / "hardware-summary.json").read_text())
        self.assertEqual(summary["save_manifest"],
                         {"manifest_digest": self.manifest_id, "resolution": {"declared": 1}})
        with self.assertRaises(SystemExit):
            stage_d.main(["--out", str(self.out), "scoreboard", "--summary-json", "board.json"])

    def test_neutral_results_carry_no_trace_of_the_feature(self):
        record = self.record()
        del record["save_binding"]
        self.analyze(record)
        summary = json.loads((self.out / "summary.json").read_text())
        self.assertEqual(set(summary), {"roms", "d0_survived", "d1_input_responsive", "d2_sustained_play",
                                        "d2_except_audio", "blockers", "crash_sites", "criteria", "policy", "timing"})

    def test_a_record_under_another_binding_is_refused(self):
        with self.assertRaises(SystemExit):
            self.analyze(self.record())
        (self.out / stage_d.SAVE_MANIFEST_PIN).write_bytes(self.manifest.read_bytes())
        good = self.record()
        self.analyze(good)
        neutral = self.record()
        del neutral["save_binding"]
        bad = [neutral, neutral | {"save_binding": None}, neutral | {stage_d.SAVE_REJECTED: "why"},
               {"schema": stage_d.RUN_SCHEMA, "crash": None, stage_d.SAVE_REJECTED: "why"},
               # Well-formed, but this header is listed.
               self.record(resolution_state="unresolved", matched_tuple=None, effective_profile="SramBanked"),
               self.record(matched_tuple=[[90, 81, 49], 69, 1]), self.record(matched_tuple=[[90, 81, 49], 69, False]),
               self.record(matched_tuple=[[90, 81, 49], 69.0, 0]), self.record(effective_profile="Eeprom16k"),
               self.record(neutral_profile="Eeprom4k"), self.record(extra=1)]
        for field in good["save_binding"]:
            bad += [self.record(**{field: value}) for value in (None, False, 0, "", "0" * 64, [])]
            missing = self.record()
            del missing["save_binding"][field]
            bad.append(missing)
        for record in bad:
            with self.subTest(binding=record.get("save_binding")), self.assertRaises(SystemExit):
                self.analyze(record)
        self.analyze(good)

    def test_an_unlisted_header_expects_the_neutral_profile(self):
        manifest = self.write_manifest("m.json", "a")
        self.manifest_id = hashlib.sha256(manifest.read_bytes()).hexdigest()
        stage_d.bind_out(self.out, manifest)
        unresolved = {"resolution_state": "unresolved", "matched_tuple": None}
        for profile in ("SramBanked", "FlashRam"):
            self.analyze(self.record(**unresolved, neutral_profile=profile, effective_profile=profile))
        for bad in (unresolved, unresolved | {"neutral_profile": None, "effective_profile": None}, {}):
            with self.assertRaises(SystemExit):
                self.analyze(self.record(**bad))

    def test_missing_neutral_profile_is_accepted_only_with_the_crash_it_causes(self):
        stage_d.bind_out(self.out, self.manifest)
        record = self.record(neutral_profile=None)
        with self.assertRaises(SystemExit):
            self.analyze(record)
        self.analyze(record | {"crash": {"location": "tools/x/src/y.rs:1:1", "message": "m", "field": 0}})

    def test_record_digest_must_agree_with_the_binding(self):
        stage_d.bind_out(self.out, self.manifest)
        crash = {"crash": {"location": "tools/x/src/y.rs:1:1", "message": "m", "field": 0}}
        for bad in ({"rom_sha256": "0" * 64}, {"rom_sha256": "0" * 64} | crash, {"rom_sha256": None}):
            with self.subTest(bad=bad), self.assertRaises(SystemExit):
                self.analyze(self.record() | bad)
        self.analyze(self.record() | {"rom_sha256": None} | crash)

    def test_resume_checks_old_records_before_it_captures(self):
        stage_d.bind_out(self.out, self.manifest)
        self.analyze(self.record())
        record = self.out / "runs" / self.ROM[:12] / "driven" / "run.json"
        record.write_text(json.dumps(self.record(matched_tuple=False)))
        with mock.patch.object(stage_d, "rom_pipeline", side_effect=AssertionError("dispatched")) as pipeline, \
                mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), self.assertRaises(SystemExit):
            stage_d.main(["--out", str(self.out), "run", "--save-manifest", str(self.manifest)])
        pipeline.assert_not_called()

    def test_roles_must_agree_on_the_neutral_profile(self):
        stage_d.bind_out(self.out, self.manifest)
        control = self.out / "runs" / self.ROM[:12] / "control"
        control.mkdir(parents=True)
        (control / "run.json").write_text(json.dumps(self.record(neutral_profile="FlashRam")))
        with self.assertRaises(SystemExit):
            self.analyze(self.record())


if __name__ == "__main__":
    unittest.main()
