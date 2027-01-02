"""Unit tests for the Stage D verdict: python3 -m unittest tools/stage-d/test_stage_d.py"""

import argparse
import contextlib
import hashlib
import io
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import field_scripts  # noqa: E402
import save_manifest  # noqa: E402
import stage_d  # noqa: E402

CRIT = stage_d.load_criteria()
FPS = stage_d.FPS
N = CRIT["driven_s"] * FPS


def run(frames, polls=None, holds=(), mute=None, crash=None, audio=None, timed_out=False, ai_buffers=None, pi_dma=None):
    n = len(frames)
    secs = n // FPS
    trace = {
        "frame": list(frames),
        "polls": list(polls) if polls is not None else [1] * n,
        "flags": [3] * n,
        "holds": [dict(h) for h in holds],
        "ai_buffers": list(ai_buffers) if ai_buffers is not None else list(range(secs)),
        "audio_nonzero": audio if audio is not None else [s * 100 for s in range(secs)],
        "snaps": [],
    }
    if pi_dma is not None:
        trace["pi_dma"] = list(pi_dma)
    return {
        "schema": stage_d.RUN_SCHEMA,
        "mute_from": mute,
        "timed_out": timed_out,
        "crash": crash,
        "trace": trace,
    }


def hold(f, to=None, reads=3, buttons=0x1000):
    return {"from": f, "to": to or f + 6, "buttons": buttons, "stick": [0, 0], "reason": "waiting", "reads": reads}


def animated(n, salt=""):
    return [f"{salt}{f:x}" for f in range(n)]


def press_schedule(start, end, every):
    return [hold(f) for f in range(start, end, every)]


STAMP = {"protocol": 5, "timing_revision": "block", "policy_digest": "1" * 64, "raw_file_key": "a" * 12}


class Verdicts(unittest.TestCase):
    def full_play(self, n=N):
        """Driven run that responds to every press from 5 s on, gameplay-like motion."""
        holds = press_schedule(300, n, 120)
        driven = run(animated(n), holds=holds)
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
        p2 = CRIT["probe_fallback_at_s"] * FPS
        probe = run(animated(p + CRIT["probe_len_s"] * FPS), holds=driven["trace"]["holds"], mute=p)
        # Active animated primary with zero divergence requires fallback before judging late_input_ignored.
        v_missing = stage_d.verdict(driven, control, probe, CRIT)
        self.assertEqual(v_missing["blocker"], "probe_missing")
        self.assertTrue(v_missing["probe_fallback_required"])
        # When the fallback window also ignores input, the final blocker is late_input_ignored.
        fallback = run(animated(p2 + CRIT["probe_len_s"] * FPS), holds=driven["trace"]["holds"], mute=p2)
        v = stage_d.verdict(driven, control, probe, CRIT, probe_fallback=fallback)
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
        v = stage_d.verdict({"schema": stage_d.RUN_SCHEMA, "timed_out": True, "crash": None, "wall_timeout": True}, None, None, CRIT)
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
        v = stage_d.verdict({"schema": stage_d.RUN_SCHEMA, "crash": {"location": "exit:-10", "message": "", "field": None}},
                            None, None, CRIT)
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
        self.assertEqual(v_after["blocker"], "probe_missing")
        p2 = CRIT["probe_fallback_at_s"] * FPS
        p2_end = (CRIT["probe_fallback_at_s"] + CRIT["probe_len_s"]) * FPS
        fb_after = run(animated(p2_end), holds=driven["trace"]["holds"], mute=p2)
        v_after_fb = stage_d.verdict(driven, control, probe_after, CRIT, probe_fallback=fb_after)
        self.assertFalse(v_after_fb["d2"], v_after_fb)
        self.assertEqual(v_after_fb["primary_probe_detail"]["verdict"], "no_divergence")
        self.assertEqual(v_after_fb["primary_probe_detail"]["compared_to"], probe_end)
        self.assertEqual(v_after_fb["blocker"], "late_input_ignored")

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

    def test_input_dependent_audio_silence_note_does_not_change_verdict(self):
        def cumulative_audio(total_secs, audible_secs):
            total = 0
            out = []
            for s in range(total_secs):
                if s in audible_secs:
                    total += 100
                out.append(total)
            return out

        probe_lo = CRIT["probe_at_s"] + stage_d.PROBE_AUDIO_SETTLE_S
        probe_hi = CRIT["probe_at_s"] + CRIT["probe_len_s"]
        late_lo_s = (N - CRIT["late_window_s"] * FPS) // FPS

        # Driven silent in late window, muted probe audible in seconds 102..119:
        # note is set, audio_silent still fails.
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = cumulative_audio(N // FPS, set(range(late_lo_s)))
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v["d2"])
        self.assertEqual(v["blocker"], "audio_silent")
        self.assertEqual(v["d2_failed"], ["audio_silent"])
        self.assertEqual(v["audio_silence"], "input_dependent")

        # Driven silent, muted probe silent in 102..119 (even if audible through 101): no note.
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = [0] * (N // FPS)
        probe["trace"]["audio_nonzero"] = cumulative_audio(probe_hi, set(range(probe_lo)))
        v_silent = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_silent["d2"])
        self.assertEqual(v_silent["blocker"], "audio_silent")
        self.assertNotIn("audio_silence", v_silent)

        # Driven audible, muted probe audible: no note, verdict unchanged.
        driven, control, probe = self.full_play()
        v_audible = stage_d.verdict(driven, control, probe, CRIT)
        self.assertTrue(v_audible["d2"])
        self.assertNotIn("audio_silence", v_audible)

        # Driven silent, muted probe missing, short, or crashed: no note, existing blocker unchanged.
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = [0] * (N // FPS)
        v_missing = stage_d.verdict(driven, control, None, CRIT)
        self.assertEqual(v_missing["blocker"], "probe_missing")
        self.assertNotIn("audio_silence", v_missing)

        p = CRIT["probe_at_s"] * FPS
        short_frames = probe["trace"]["frame"][: p + 300]
        probe_short = run(short_frames, holds=driven["trace"]["holds"], mute=p)
        v_short = stage_d.verdict(driven, control, probe_short, CRIT)
        self.assertEqual(v_short["blocker"], "probe_timeout")
        self.assertNotIn("audio_silence", v_short)

        probe_crash = run(
            short_frames,
            holds=driven["trace"]["holds"],
            mute=p,
            crash={"location": "/abs/fn64/crates/fn64-abi/src/x.rs:42:1", "message": "boom", "field": len(short_frames)},
        )
        v_crash = stage_d.verdict(driven, control, probe_crash, CRIT)
        self.assertEqual(v_crash["blocker"], "probe_crash:crates/fn64-abi/src/x.rs:42")
        self.assertNotIn("audio_silence", v_crash)

        # Threshold edge: 16/18 (88.9%) -> no note; 17/18 (94.4%) -> note set.
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = [0] * (N // FPS)
        probe["trace"]["audio_nonzero"] = cumulative_audio(probe_hi, set(range(probe_lo, probe_lo + 16)))
        v_edge_low = stage_d.verdict(driven, control, probe, CRIT)
        self.assertEqual(v_edge_low["blocker"], "audio_silent")
        self.assertNotIn("audio_silence", v_edge_low)

        probe["trace"]["audio_nonzero"] = cumulative_audio(probe_hi, set(range(probe_lo, probe_lo + 17)))
        v_edge_high = stage_d.verdict(driven, control, probe, CRIT)
        self.assertEqual(v_edge_high["blocker"], "audio_silent")
        self.assertEqual(v_edge_high["audio_silence"], "input_dependent")

        # Exact 89% vs 90% boundary on a 100-second settled probe window.
        wide_crit = CRIT | {"driven_s": 210, "probe_len_s": 102}
        wide_n = wide_crit["driven_s"] * FPS
        driven, control, probe = self.full_play(n=wide_n)
        wide_end = (wide_crit["probe_at_s"] + wide_crit["probe_len_s"]) * FPS
        first_after = min(h["from"] for h in driven["trace"]["holds"] if h["from"] >= p)
        probe = run(animated(first_after) + ["frozen"] * (wide_end - first_after), holds=driven["trace"]["holds"], mute=p)
        driven["trace"]["audio_nonzero"] = [0] * (wide_n // FPS)
        probe["trace"]["audio_nonzero"] = cumulative_audio(wide_end // FPS, set(range(probe_lo, probe_lo + 89)))
        self.assertNotIn("audio_silence", stage_d.verdict(driven, control, probe, wide_crit))
        probe["trace"]["audio_nonzero"] = cumulative_audio(wide_end // FPS, set(range(probe_lo, probe_lo + 90)))
        self.assertEqual(stage_d.verdict(driven, control, probe, wide_crit)["audio_silence"], "input_dependent")

    def test_polling_pi_load_aware_passes_legitimate_loads_and_rejects_true_death(self):
        lo_s = (N - CRIT["late_window_s"] * FPS) // FPS
        total_secs = N // FPS

        def build_pi_dma(heavy_secs, per_sec=80):
            total = 0
            out = []
            for s in range(total_secs):
                total += per_sec if s in heavy_secs else 2
                out.append(total)
            return out

        # 1. Legitimate 7s level-loading pause mid-late-window with active final 15s -> passes D2.
        driven, control, probe = self.full_play()
        for s in range(lo_s + 10, lo_s + 17):
            driven["trace"]["polls"][s * FPS:(s + 1) * FPS] = [0] * FPS
        v_load = stage_d.verdict(driven, control, probe, CRIT)
        self.assertTrue(v_load["d2"], v_load)
        self.assertGreaterEqual(v_load["late"]["poll_fraction"], 0.75)

        # 2. Longer 18s heavy PI-DMA loading pause (raw poll_fraction = 0.70 < 0.75,
        # pi_dma_delta = 80 > 50, PI-adjusted = 42/42 = 1.0, active final 15s) -> passes D2.
        driven, control, probe = self.full_play()
        heavy = set(range(lo_s + 5, lo_s + 23))
        for s in heavy:
            driven["trace"]["polls"][s * FPS:(s + 1) * FPS] = [0] * FPS
        driven["trace"]["pi_dma"] = build_pi_dma(heavy, per_sec=80)
        v_pi = stage_d.verdict(driven, control, probe, CRIT)
        self.assertTrue(v_pi["d2"], v_pi)
        self.assertAlmostEqual(v_pi["late"]["poll_fraction"], 0.7, places=3)
        self.assertAlmostEqual(v_pi["late"]["poll_fraction_pi_adjusted"], 1.0, places=3)

        # 3. Negative control: true polling death (poll_fraction = 0.0 in late window) STILL fails.
        driven, control, probe = self.full_play()
        driven["trace"]["polls"][lo_s * FPS:] = [0] * (N - lo_s * FPS)
        v_dead = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_dead["d2"])
        self.assertIn("polling_stopped", v_dead["d2_failed"])

        # 4. Negative control: polling active for 45s (0.75) then dies permanently in final 15s -> STILL fails!
        driven, control, probe = self.full_play()
        final_15 = N - CRIT["poll_recent_s"] * FPS
        driven["trace"]["polls"][final_15:] = [0] * (N - final_15)
        v_tail_dead = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_tail_dead["d2"])
        self.assertEqual(v_tail_dead["blocker"], "polling_stopped")
        self.assertIn("polling_stopped", v_tail_dead["d2_failed"])

        # 5. Negative control: polling dies for final 16s EVEN WITH heavy PI-DMA storm -> STILL fails!
        driven, control, probe = self.full_play()
        tail_heavy = set(range(total_secs - 16, total_secs))
        for s in tail_heavy:
            driven["trace"]["polls"][s * FPS:(s + 1) * FPS] = [0] * FPS
        driven["trace"]["pi_dma"] = build_pi_dma(tail_heavy, per_sec=100)
        v_tail_pi = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_tail_pi["d2"])
        self.assertEqual(v_tail_pi["blocker"], "polling_stopped")

        # 6. Negative control: 18s unpolled pause with LOW PI-DMA (delta=10 <= 50) -> STILL fails!
        driven, control, probe = self.full_play()
        for s in heavy:
            driven["trace"]["polls"][s * FPS:(s + 1) * FPS] = [0] * FPS
        driven["trace"]["pi_dma"] = build_pi_dma(heavy, per_sec=10)
        v_low_pi = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_low_pi["d2"])
        self.assertEqual(v_low_pi["blocker"], "polling_stopped")

        # 7. Negative control: degenerate 45s heavy PI-DMA storm with only 15 polled seconds -> STILL fails!
        driven, control, probe = self.full_play()
        storm = set(range(lo_s, lo_s + 45))
        for s in storm:
            driven["trace"]["polls"][s * FPS:(s + 1) * FPS] = [0] * FPS
        driven["trace"]["pi_dma"] = build_pi_dma(storm, per_sec=120)
        v_storm = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_storm["d2"])
        self.assertEqual(v_storm["blocker"], "polling_stopped")

    def test_sfx_only_audio_passes_while_dead_or_silent_audio_still_fails(self):
        total_secs = N // FPS
        lo_s = (N - CRIT["late_window_s"] * FPS) // FPS

        def cumulative(active_secs, step=100):
            total = 0
            out = []
            for s in range(total_secs):
                if s in active_secs:
                    total += step
                out.append(total)
            return out

        # 1. Positive: legitimate SFX-only gameplay (ai=1.0 >= 0.95, full_aud >= 0.45, late_aud=0.30 >= 0.25).
        driven, control, probe = self.full_play()
        # Exact boundary including second 0: 66 early seconds (0..65) + 15 late seconds (120..134)
        # -> full = 81/180 = 0.450 exactly, late = 15/60 = 0.250 exactly, ai = 1.0.
        audible_edge = set(range(0, 66)) | set(range(lo_s, lo_s + 15))
        driven["trace"]["audio_nonzero"] = cumulative(audible_edge)
        driven["trace"]["ai_buffers"] = cumulative(set(range(total_secs)), step=1)
        v_sfx_edge = stage_d.verdict(driven, control, probe, CRIT)
        self.assertTrue(v_sfx_edge["d2"], v_sfx_edge)
        self.assertAlmostEqual(v_sfx_edge["late"]["audio_fraction"], 0.25, places=3)
        self.assertAlmostEqual(v_sfx_edge["late"]["full_audio_fraction"], 0.45, places=3)
        self.assertGreaterEqual(v_sfx_edge["late"]["ai_fraction"], 0.95)

        # One second below full_audio_fraction threshold (80/180 = 0.444 < 0.45) -> FAILS audio_silent.
        driven_under, control_u, probe_u = self.full_play()
        driven_under["trace"]["audio_nonzero"] = cumulative(set(range(0, 65)) | set(range(lo_s, lo_s + 15)))
        driven_under["trace"]["ai_buffers"] = cumulative(set(range(total_secs)), step=1)
        v_sfx_under = stage_d.verdict(driven_under, control_u, probe_u, CRIT)
        self.assertFalse(v_sfx_under["d2"])
        self.assertEqual(v_sfx_under["blocker"], "audio_silent")

        # 2. Negative control: completely dead audio (ai = 0.0, aud = 0.0) -> STILL fails audio_silent.
        driven, control, probe = self.full_play()
        driven["trace"]["ai_buffers"] = [0] * total_secs
        driven["trace"]["audio_nonzero"] = [0] * total_secs
        v_dead = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_dead["d2"])
        self.assertEqual(v_dead["blocker"], "audio_silent")
        self.assertEqual(v_dead["d2_failed"], ["audio_silent"])

        # 3. Negative control: late audio dead (late_aud = 0.0) despite ai = 1.0 and high full_aud -> STILL fails!
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = cumulative(set(range(1, lo_s)))
        v_late_dead = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_late_dead["d2"])
        self.assertEqual(v_late_dead["blocker"], "audio_silent")

        # 4. Negative control: late audio below 0.25 (12/60 = 0.20) -> STILL fails!
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = cumulative(set(range(1, lo_s)) | set(range(lo_s, lo_s + 12)))
        v_late_low = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_late_low["d2"])
        self.assertEqual(v_late_low["blocker"], "audio_silent")

        # 5. Negative control: AI DMA below 0.95 (51/60 = 0.85) with late_aud = 0.35 -> STILL fails!
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = cumulative(set(range(1, lo_s)) | set(range(lo_s, lo_s + 21)))
        driven["trace"]["ai_buffers"] = cumulative(set(range(lo_s + 51)), step=1)
        v_ai_low = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_ai_low["d2"])
        self.assertEqual(v_ai_low["blocker"], "audio_silent")

        # 6. Negative control: full run audio below 0.45 (only 21 late seconds audible -> 21/179 = 0.117) -> STILL fails!
        driven, control, probe = self.full_play()
        driven["trace"]["audio_nonzero"] = cumulative(set(range(lo_s, lo_s + 21)))
        v_full_low = stage_d.verdict(driven, control, probe, CRIT)
        self.assertFalse(v_full_low["d2"])
        self.assertEqual(v_full_low["blocker"], "audio_silent")

    def test_fallback_late_probe_triggers_only_for_active_cutscene_with_zero_divergence(self):
        p1 = CRIT["probe_at_s"] * FPS
        p1_end = (CRIT["probe_at_s"] + CRIT["probe_len_s"]) * FPS
        p2 = CRIT["probe_fallback_at_s"] * FPS
        p2_end = (CRIT["probe_fallback_at_s"] + CRIT["probe_len_s"]) * FPS

        # 1. Positive: primary probe [100s, 120s] has active polling + animation (change_fraction = 1.0 > 0.5)
        # with zero divergence; fallback probe [140s, 160s] responds cleanly -> D2 PASS!
        driven, control, _ = self.full_play()
        holds = driven["trace"]["holds"]
        primary_no_div = run(driven["trace"]["frame"][:p1_end], holds=holds, mute=p1)
        first_after_p2 = min(h["from"] for h in holds if h["from"] >= p2)
        fallback_responds = run(
            driven["trace"]["frame"][:first_after_p2] + ["fb-muted"] * (p2_end - first_after_p2),
            holds=holds,
            mute=p2,
        )
        self.assertTrue(stage_d.needs_fallback_probe(driven, primary_no_div, CRIT))

        # Both explicit probe_fallback kwarg and replay()'s 3-tuple path pass D2 cleanly.
        asked = []

        def fake_role(role, seconds, mute_from_s):
            asked.append((role, seconds, mute_from_s))
            return {
                "driven": driven,
                "control": control,
                "probe": primary_no_div,
                "probe_fallback": fallback_responds,
            }[role]

        replayed = stage_d.replay(CRIT, fake_role)
        self.assertEqual(len(replayed), 4)
        self.assertEqual(
            asked,
            [
                ("driven", 180, None),
                ("control", 90, 0),
                ("probe", 120, 100),
                ("probe_fallback", 160, 140),
            ],
        )
        v_replayed = stage_d.verdict(*replayed, CRIT)
        self.assertTrue(v_replayed["d2"], v_replayed)
        self.assertEqual(v_replayed["probe_window"], "fallback")
        self.assertEqual(v_replayed["primary_probe_detail"]["verdict"], "no_divergence")

        v_explicit = stage_d.verdict(driven, control, primary_no_div, CRIT, probe_fallback=fallback_responds)
        self.assertTrue(v_explicit["d2"], v_explicit)
        self.assertEqual(v_explicit["probe_window"], "fallback")
        self.assertEqual(v_explicit["primary_probe_detail"]["verdict"], "no_divergence")

        # 1b. B1 negative controls: fallback can NEVER earn D2 without a valid muted primary probe.
        # Standalone fallback in primary slot (no primary evidence) -> fails!
        v_standalone_fb = stage_d.verdict(driven, control, fallback_responds, CRIT)
        self.assertFalse(v_standalone_fb["d2"])
        self.assertEqual(v_standalone_fb["probe_detail"]["verdict"], "muted_run_failed")
        self.assertEqual(v_standalone_fb["blocker"], "probe_timeout")
        # Unmuted primary (mute_from=None) + responsive fallback -> fails!
        unmuted_primary = run(driven["trace"]["frame"][:p1_end], holds=holds, mute=None)
        self.assertFalse(stage_d.needs_fallback_probe(driven, unmuted_primary, CRIT))
        v_unmuted = stage_d.verdict(driven, control, unmuted_primary, CRIT, probe_fallback=fallback_responds)
        self.assertFalse(v_unmuted["d2"])
        self.assertEqual(v_unmuted["probe_detail"]["verdict"], "muted_run_failed")
        # Wrong mute_from in fallback slot -> fails!
        bad_mute_fb = run(fallback_responds["trace"]["frame"], holds=holds, mute=p1)
        v_bad_fb = stage_d.verdict(driven, control, primary_no_div, CRIT, probe_fallback=bad_mute_fb)
        self.assertFalse(v_bad_fb["d2"])
        self.assertEqual(v_bad_fb["probe_detail"]["verdict"], "muted_run_failed")

        # 1c. N2 negative controls: removing every hold from [100s, 120s) while keeping later holds
        # yields no_delivered_input in primary (NOT no_divergence) and MUST NOT trigger fallback;
        # if frames STILL diverge inside [100s, 120s) with no delivered press there, it MUST report
        # nondeterministic (never cacheable late_input_ignored).
        no_p1_holds = [h for h in holds if h["to"] <= p1 or h["from"] >= p1_end]
        driven_no_p1_in = run(driven["trace"]["frame"], holds=no_p1_holds)
        primary_no_p1_in = run(driven_no_p1_in["trace"]["frame"][:p1_end], holds=no_p1_holds, mute=p1)
        self.assertFalse(stage_d.needs_fallback_probe(driven_no_p1_in, primary_no_p1_in, CRIT))
        v_no_p1_in = stage_d.verdict(
            driven_no_p1_in, control, primary_no_p1_in, CRIT, probe_fallback=fallback_responds
        )
        self.assertFalse(v_no_p1_in["d2"])
        self.assertEqual(v_no_p1_in["probe_detail"]["verdict"], "no_delivered_input")
        self.assertEqual(v_no_p1_in["blocker"], "late_input_ignored")

        nondet_no_in_frames = list(driven_no_p1_in["trace"]["frame"][:p1_end])
        nondet_no_in_frames[p1 + 50] = "spontaneous-divergence"
        primary_nondet_no_in = run(nondet_no_in_frames, holds=no_p1_holds, mute=p1)
        v_nondet_no_in = stage_d.verdict(
            driven_no_p1_in, control, primary_nondet_no_in, CRIT, probe_fallback=fallback_responds
        )
        self.assertFalse(v_nondet_no_in["d2"])
        self.assertEqual(v_nondet_no_in["probe_detail"]["verdict"], "nondeterministic")
        self.assertEqual(v_nondet_no_in["probe_detail"]["prefix_divergence"], p1 + 50)
        self.assertEqual(v_nondet_no_in["blocker"], "nondeterministic")

        # 2. Negative control: primary probe sees a REAL HANG / static screen (change_fraction = 0.0) ->
        # fallback MUST NOT trigger and MUST NOT mask the hang even if supplied!
        hung_driven, control_h, _ = self.full_play()
        hung_driven["trace"]["frame"][p1:p1_end] = ["stuck"] * (p1_end - p1)
        hung_driven["trace"]["flags"][p1:p1_end] = [2] * (p1_end - p1)
        hung_primary = run(hung_driven["trace"]["frame"][:p1_end], holds=hung_driven["trace"]["holds"], mute=p1)
        self.assertFalse(stage_d.needs_fallback_probe(hung_driven, hung_primary, CRIT))
        v_hung = stage_d.verdict(hung_driven, control_h, hung_primary, CRIT, probe_fallback=fallback_responds)
        self.assertFalse(v_hung["d2"])
        self.assertEqual(v_hung["blocker"], "late_input_ignored")
        self.assertNotIn("probe_window", v_hung)

        # 3. Negative control: blinking 2-frame static prompt (change_fraction = 1.0, distinct < 0.05) ->
        # fallback MUST NOT trigger!
        blink_driven, control_b, _ = self.full_play()
        blink_driven["trace"]["frame"][p1:p1_end] = [f"blink-{i % 2}" for i in range(p1_end - p1)]
        blink_primary = run(blink_driven["trace"]["frame"][:p1_end], holds=blink_driven["trace"]["holds"], mute=p1)
        self.assertFalse(stage_d.needs_fallback_probe(blink_driven, blink_primary, CRIT))

        # 4. Negative control: primary probe has a weak/glitch divergence (verdict == "responds" with
        # only 10 divergent fields), late_response, nondeterminism, or crash -> fallback MUST NOT mask it!
        glitch_frames = list(driven["trace"]["frame"][:p1_end])
        glitch_frames[p1_end - 10:] = ["glitch"] * 10
        primary_glitch = run(glitch_frames, holds=holds, mute=p1)
        self.assertFalse(stage_d.needs_fallback_probe(driven, primary_glitch, CRIT))
        v_glitch = stage_d.verdict(driven, control, primary_glitch, CRIT, probe_fallback=fallback_responds)
        self.assertFalse(v_glitch["d2"])
        self.assertEqual(v_glitch["blocker"], "late_input_ignored")

        nondet_frames = list(driven["trace"]["frame"][:p1_end])
        nondet_frames[10] = "noise"
        primary_nondet = run(nondet_frames, holds=holds, mute=p1)
        self.assertFalse(stage_d.needs_fallback_probe(driven, primary_nondet, CRIT))
        v_nondet = stage_d.verdict(driven, control, primary_nondet, CRIT, probe_fallback=fallback_responds)
        self.assertFalse(v_nondet["d2"])
        self.assertEqual(v_nondet["blocker"], "nondeterministic")

        # 5. Negative control: primary probe qualifies, but fallback probe ALSO has zero divergence -> FAILS!
        fallback_no_div = run(driven["trace"]["frame"][:p2_end], holds=holds, mute=p2)
        v_still_ignored = stage_d.verdict(driven, control, primary_no_div, CRIT, probe_fallback=fallback_no_div)
        self.assertFalse(v_still_ignored["d2"])
        self.assertEqual(v_still_ignored["blocker"], "late_input_ignored")
        self.assertEqual(v_still_ignored["probe_window"], "fallback")

        # 6. End-to-end analyze & M1 resume check:
        # Missing fallback reports probe_missing (never reusable late_input_ignored);
        # once resume captures probe_fallback/run.json, analyze scores D2 cleanly.
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            rom_sha = "cd" * 32
            power_on = {"save_type": "None", "save": "blank", "accessory": "blank"}
            (out / "selection.json").write_text(json.dumps({"roms": [{"sha256": rom_sha, "path": "/absent"}]}))
            for role, rec in (
                ("driven", driven),
                ("control", control),
                ("probe", primary_no_div),
            ):
                rdir = out / "runs" / rom_sha[:12] / role
                rdir.mkdir(parents=True)
                (rdir / "run.json").write_text(json.dumps(rec | {"rom_sha256": rom_sha, "power_on": power_on}))
            with contextlib.redirect_stdout(io.StringIO()):
                stage_d.main(["--out", str(out), "analyze"])
            incomplete = json.loads((out / "verdicts.json").read_text())[rom_sha]
            self.assertFalse(incomplete["d2"])
            self.assertEqual(incomplete["blocker"], "probe_missing")
            self.assertTrue(incomplete["probe_fallback_required"])

            # Resume captures only the missing probe_fallback (skipping cached driven/control/probe).
            captured = []

            def fake_capture(args, _gate, _rom, out_dir, seconds, mute_from_s, *_a):
                if (out_dir / "run.json").exists():
                    return stage_d.load_run(out_dir / "run.json")
                captured.append((out_dir.name, seconds, mute_from_s))
                out_dir.mkdir(parents=True, exist_ok=True)
                rec = fallback_responds | {"rom_sha256": rom_sha, "power_on": power_on}
                stage_d.write_json(out_dir / "run.json", rec)
                return rec

            with mock.patch.object(stage_d, "capture", side_effect=fake_capture), \
                    mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    contextlib.redirect_stdout(io.StringIO()):
                stage_d.main(["--out", str(out), "run"])
            self.assertEqual(captured, [("probe_fallback", 160, 140)])
            verdicts = json.loads((out / "verdicts.json").read_text())
            self.assertTrue(verdicts[rom_sha]["d2"], verdicts[rom_sha])
            self.assertEqual(verdicts[rom_sha]["probe_window"], "fallback")
            summary = json.loads((out / "summary.json").read_text())
            self.assertEqual(summary["default_pak"], "no-save")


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


@unittest.skipUnless(os.name == "posix", "process groups")
class StopCapture(unittest.TestCase):
    def start(self, code):
        proc = subprocess.Popen([sys.executable, "-c", code], stdout=subprocess.PIPE, start_new_session=True)
        self.addCleanup(proc.stdout.close)
        self.addCleanup(proc.wait)
        self.addCleanup(proc.kill)
        return proc

    def test_a_capture_that_ended_before_the_signal(self):
        # The end of the process, not the end of the wait for it, is the moment
        # in which macOS refuses a signal to the group.
        for drain in (False, True):
            with self.subTest(drain=drain):
                proc = self.start("raise SystemExit(3)")
                os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOWAIT)
                self.assertIsNone(proc.returncode)
                stage_d.stop_capture(proc, drain_group=drain)
                self.assertEqual(proc.returncode, 3)

    def test_a_capture_that_is_still_ending(self):
        proc = self.start("import time; time.sleep(.3); raise SystemExit(3)")
        with mock.patch.object(os, "killpg", side_effect=PermissionError):
            stage_d.stop_capture(proc, drain_group=True)
        self.assertEqual(proc.returncode, 3)

    def test_a_child_that_ended_during_the_drain(self):
        proc = self.start("raise SystemExit(0)")
        sent = []

        def killpg(pid, sig):
            sent.append(sig)
            if sig == 0:
                raise PermissionError
        with mock.patch.object(os, "killpg", killpg):
            stage_d.stop_capture(proc, drain_group=True)
        self.assertEqual(sent, [signal.SIGTERM, 0])

    def test_a_refused_signal_to_a_running_capture_is_reported(self):
        proc = self.start("import time; time.sleep(60)")
        with mock.patch.object(os, "killpg", side_effect=PermissionError) as killpg, \
                mock.patch.object(stage_d, "ENDING_SECS", .1), self.assertRaises(PermissionError):
            stage_d.stop_capture(proc, drain_group=True)
        self.assertIsNone(proc.poll())
        # The wait for its end is spent once.
        killpg.assert_called_once_with(proc.pid, signal.SIGTERM)

    def test_a_capture_that_hangs_is_killed_after_the_grace(self):
        proc = self.start("import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); print('up', flush=True); "
                          "time.sleep(60)")
        self.assertEqual(proc.stdout.readline(), b"up\n")
        with mock.patch.object(stage_d, "STOP_GRACE_SECS", .2):
            stage_d.stop_capture(proc, drain_group=True)
        self.assertEqual(proc.returncode, -signal.SIGKILL)

    def test_a_running_capture_is_stopped(self):
        proc = self.start("import time; time.sleep(60)")
        stage_d.stop_capture(proc, drain_group=True)
        self.assertEqual(proc.returncode, -signal.SIGTERM)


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


class Comparable(unittest.TestCase):
    """The generic player's three records of one ROM."""
    OLD = STAMP
    NEW = STAMP | {"timing_revision": "issue"}
    COLD = {"save_type": "SramBanked", "save": "blank", "accessory": "none"}

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.out = Path(tmp.name)
        self.rom = "ab" * 32
        (self.out / "selection.json").write_text(json.dumps({"roms": [{"sha256": self.rom, "path": "/absent"}]}))

    def roles(self, *changes):
        return [r | {"rom_sha256": self.rom} | c for r, c in zip(Verdicts().full_play(), changes)]

    def put(self, records):
        shutil.rmtree(self.out / "runs", ignore_errors=True)
        for role, record in zip(stage_d.ROLES, records):
            root = self.out / "runs" / self.rom[:12] / role
            root.mkdir(parents=True)
            (root / "run.json").write_text(json.dumps(record))

    def main(self, *argv):
        with contextlib.redirect_stdout(io.StringIO()), mock.patch.object(stage_d, "run_slot_prefix", return_value=[]):
            stage_d.main(["--out", str(self.out), *argv])

    def refused(self, records, why):
        with self.assertRaisesRegex(stage_d.UnknownRun, why):
            stage_d.verdict(*records, CRIT)
        with self.assertRaisesRegex(stage_d.UnknownRun, why):
            stage_d.replay(CRIT, lambda role, *_: records[stage_d.ROLES.index(role)])
        self.put(records)
        with self.assertRaisesRegex(SystemExit, f"runs/{self.rom[:12]}: .*{why}"):
            self.main("analyze")
        with mock.patch.object(stage_d, "capture", side_effect=AssertionError("captured")), \
                self.assertRaisesRegex(SystemExit, why):
            self.main("run")
        self.assertFalse((self.out / "verdicts.json").exists())

    def test_records_of_one_stamp_or_all_from_before_stamps_are_scored(self):
        saved_nothing = {"save": {"written_at_start": False, "pak": {"written_at_start": False}}}
        for change in ({}, saved_nothing, {"timing_stamp": self.NEW, "power_on": self.COLD},
                       {"timing_stamp": self.NEW, "power_on": self.COLD | {"accessory": "blank"}}):
            with self.subTest(change=change):
                records = self.roles(change, change, change)
                self.assertTrue(stage_d.verdict(*records, CRIT)["d2"])
                self.put(records)
                self.main("analyze")
                (self.out / "verdicts.json").unlink()

    def test_records_of_different_stamps_are_never_compared(self):
        old, new, none = ({"timing_stamp": self.OLD}, {"timing_stamp": self.NEW}, {})
        for changes in ((old, new, new), (old, old, new), (none, new, new), (new, new, none), (new, none, new)):
            with self.subTest(changes=changes):
                self.refused(self.roles(*changes), "different timing stamps")

    def test_a_generic_run_from_a_save_is_never_scored(self):
        written = {"sha256": "1" * 64}
        for change in ({"power_on": self.COLD | {"save": written}}, {"power_on": self.COLD | {"accessory": written}},
                       {"save": {"written_at_start": True, "pak": None}},
                       {"save": {"written_at_start": False, "pak": {"written_at_start": True}}}):
            with self.subTest(change=change):
                self.refused(self.roles(change, change, change), "began with a save")

    def test_a_record_without_a_boot_does_not_count_as_another_stamp(self):
        crash = {"crash": {"location": "tools/x/src/y.rs:1:1", "message": "m", "field": 0}}
        stamped = self.roles(*[{"timing_stamp": self.NEW, "power_on": self.COLD}] * 3)
        for control in ({"schema": stage_d.RUN_SCHEMA} | crash, run([]) | crash | {"rom_sha256": None}):
            self.assertFalse(stage_d.verdict(stamped[0], control, stamped[2], CRIT)["d1"])

    def test_a_control_of_another_stamp_ends_the_run_when_it_is_captured(self):
        driven, control, _ = self.roles({}, {"timing_stamp": self.NEW}, {})
        asked = []

        def capture(_args, _gate, _rom, root, *_):
            asked.append(root.name)
            return {"driven": driven, "control": control}[root.name]
        with mock.patch.object(stage_d, "capture", side_effect=capture), \
                self.assertRaisesRegex(SystemExit, f"runs/{self.rom[:12]}: .*different timing stamps"):
            self.main("run")
        self.assertEqual(asked, ["driven", "control"])
        self.assertFalse((self.out / "verdicts.json").exists())


class FieldScripts(unittest.TestCase):
    BLANK = {"save_type": "neutral", "save": "blank", "accessory": "none"}
    BEGAN = BLANK | {"save_type": "SramBanked"}
    # Part of every path here. No refusal, record or result may repeat it.
    PRIVATE = "private-name"
    IMAGE = b"\x80\x37\x12\x40".ljust(0x1000, b"\1")
    ROM = hashlib.sha256(IMAGE).hexdigest()

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve() / self.PRIVATE
        self.out = self.tmp / "out"
        self.out.mkdir(parents=True)
        self.rom = self.tmp / "rom.z64"
        self.rom.write_bytes(self.IMAGE)
        self.script = self.tmp / "rows.json"
        self.script.write_text(json.dumps([[0, 0, 0]] * N))
        self.script_id = hashlib.sha256(self.script.read_bytes()).hexdigest()
        self.table = self.write_table("table.json")
        self.table_id = hashlib.sha256(self.table.read_bytes()).hexdigest()
        self.select(self.rom)

    def select(self, rom):
        self.sel = [{"sha256": self.ROM, "path": str(rom)}]
        (self.out / "selection.json").write_text(json.dumps({"roms": self.sel}))

    def bind(self, table):
        return stage_d.bind_scripts(self.out, table, self.sel, CRIT)

    def entry(self, **change):
        return {"field_clock": "stage-d", "path": str(self.script), "sha256": self.script_id, "fields": N,
                "timing_stamp": STAMP, "start": self.BLANK} | change

    def write_table(self, name, **change):
        return self.write_doc(name, {"schema": field_scripts.SCHEMA, "scripts": {self.ROM: self.entry(**change)}})

    def write_doc(self, name, doc):
        path = self.tmp / name
        path.write_text(json.dumps(doc))
        return path

    def binding(self, **change):
        return {"table_sha256": self.table_id, "script_sha256": self.script_id, "input_digest": self.ROM,
                "field_clock": "stage-d", "fields": N, "timing_stamp": STAMP,
                "start": self.BLANK} | change

    def scripted(self, record, **change):
        return record | {"rom_sha256": self.ROM, "timing_stamp": STAMP, "power_on": self.BEGAN,
                         "field_script": self.binding(**change)}

    def put(self, *records):
        for role, record in zip(stage_d.ROLES, records):
            if record is None:
                continue
            root = self.out / "runs" / self.ROM[:12] / role
            root.mkdir(parents=True, exist_ok=True)
            (root / "run.json").write_text(json.dumps(record))

    def main(self, *argv):
        with contextlib.redirect_stdout(io.StringIO()):
            stage_d.main(["--out", str(self.out), *argv])

    def files(self):
        return {p.name for p in self.out.iterdir()} - {"selection.json", "runs"}

    def result(self, name):
        return json.loads((self.out / name).read_text())

    def refuse_run(self, *argv):
        with mock.patch.object(stage_d, "rom_pipeline", side_effect=AssertionError("dispatched")) as pipeline, \
                mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), self.assertRaises(SystemExit) as why, \
                contextlib.redirect_stderr(io.StringIO()) as err:
            self.main("run", *argv)
        pipeline.assert_not_called()
        self.assertNotIn(self.PRIVATE, f"{why.exception}{err.getvalue()}")
        return f"{why.exception}{err.getvalue()}"

    def test_a_full_scripted_d2_stays_out_of_the_generic_score(self):
        roles = Verdicts().full_play()
        self.bind(self.table)
        self.put(*(self.scripted(r) for r in roles))
        self.main("analyze")
        self.assertEqual(self.files(), {"field-scripts.json", "script-verdicts.json", "script-summary.json"})
        summary = self.result("script-summary.json")
        self.assertEqual(summary["schema"], stage_d.SCRIPT_SUMMARY_SCHEMA)
        self.assertEqual(summary["script_assisted_by_seconds"]["180"]["d2_sustained_play"], 1)
        self.assertEqual(summary["field_scripts"], {self.ROM[:12]: self.binding()})
        # Nothing that reads the generic counts finds one, even in a renamed copy.
        self.assertFalse(set(summary) & set(stage_d.summarize({})))
        row = self.result("script-verdicts.json")[self.ROM]
        self.assertEqual(row, {"field_script": self.binding(), "script_seconds": 180, "verdict": stage_d.verdict(*roles, CRIT)})
        board = self.tmp / "board.json"
        board.write_text(before := json.dumps({"stage_d_playable": 7}))
        for generic_copy in (False, True):
            if generic_copy:
                (self.out / "summary.json").write_text(json.dumps(summary["script_assisted_by_seconds"]["180"]))
            with self.subTest(generic_copy=generic_copy), self.assertRaises(SystemExit):
                self.main("scoreboard", "--summary-json", str(board))
            self.assertEqual(board.read_text(), before)

    def test_a_harness_failure_is_never_a_result(self):
        driven, control, probe = (self.scripted(r) for r in Verdicts().full_play())
        failed = {"schema": stage_d.RUN_SCHEMA, "crash": None, "harness_failure": "why"}
        self.bind(self.table)
        for records in ((self.scripted(failed),), (failed,), (driven, control, self.scripted(failed)),
                        (driven, self.scripted(failed), probe)):
            with self.subTest(records=len(records)):
                self.put(*records)
                self.main("analyze")
                summary = self.result("script-summary.json")
                self.assertEqual(summary["harness_failures"], 1)
                self.assertEqual(summary["script_assisted_by_seconds"], {})
                self.assertEqual(self.result("script-verdicts.json")[self.ROM],
                                 {"field_script": self.binding(), "harness_failure": "why"})
        # Without a trace no other scorer can use it, and no control or probe follows.
        self.assertFalse(any(stage_d.verdict(failed, None, None, CRIT)[tier] for tier in ("d0", "d1", "d2")))
        asked = []
        stage_d.replay(CRIT, lambda role, *_: asked.append(role) or failed)
        self.assertEqual(asked, ["driven"])

    def capture(self, end, *, cap_secs=5, **given):
        """The command `capture` launched and its record, from a probe that names a private path on
        stderr and then runs `end`. An exit code stands for itself."""
        end = f"exit {end}" if isinstance(end, int) else end
        args = argparse.Namespace(policy=Path("p.toml"), cap_secs=cap_secs, nice=10, ffmpeg=None, diag_census=False,
                                  run_slot=["sh", "-c", f"echo /{self.PRIVATE}/x >&2; echo why >&2; {end}"], **given)
        out = Path(tempfile.mkdtemp(dir=self.tmp))
        with mock.patch.object(stage_d.subprocess, "Popen", wraps=stage_d.subprocess.Popen) as popen:
            run = stage_d.capture(args, stage_d.Gate(1, 1e9), Path("rom.z64"), out, 1.0, None, False)
        self.assertEqual(json.loads((out / "run.json").read_text()), run)
        return popen.call_args.args[0], run

    def settled(self, end, **given):
        """What a scripted capture says of a probe that ended this way."""
        _, run = self.capture(end, field_scripts=Path("t.json"), **given)
        self.assertNotIn(self.PRIVATE, json.dumps(run))
        self.assertFalse(run["crash"] and "harness_failure" in run)
        return run

    def test_the_probe_gets_the_table_instead_of_the_policy(self):
        # Without default_pak on args (e.g. paired.py / runtime_run.py on older binaries),
        # capture() must not inject --default-pak; generic CLI opts in explicitly.
        compat, _ = self.capture(3)
        generic, _ = self.capture(3, default_pak="no-save")
        explicit, _ = self.capture(4, field_scripts=None, default_pak="no-save")
        no_pak, _ = self.capture(4, default_pak="none")
        scripted, _ = self.capture(5, field_scripts=Path("t.json"))
        self.assertEqual(
            compat[compat.index("--policy"):],
            ["--policy", "p.toml", "--seconds", "1.0", "--timeout-secs", "5"],
        )
        self.assertEqual(
            generic[generic.index("--policy"):],
            ["--policy", "p.toml", "--seconds", "1.0", "--timeout-secs", "5", "--default-pak", "no-save"],
        )
        self.assertEqual(explicit[explicit.index("--policy"):], generic[generic.index("--policy"):])
        self.assertEqual(
            no_pak[no_pak.index("--policy"):],
            ["--policy", "p.toml", "--seconds", "1.0", "--timeout-secs", "5"],
        )
        self.assertNotIn("--policy", scripted)
        self.assertNotIn("--default-pak", scripted)
        self.assertEqual(scripted[scripted.index("--field-scripts"):],
                         ["--field-scripts", "t.json", "--seconds", "1.0", "--timeout-secs", "5"])

    def test_default_pak_mode_is_bound_to_out_and_validated_on_resume(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            rom_sha = "ef" * 32
            (out / "selection.json").write_text(json.dumps({"roms": [{"sha256": rom_sha, "path": "/absent"}]}))
            driven, control, probe = Verdicts().full_play()
            save_free_none = {"save_type": "None", "save": "blank", "accessory": "none"}
            save_free_blank = {"save_type": "None", "save": "blank", "accessory": "blank"}
            sram_none = {"save_type": "SramBanked", "save": "blank", "accessory": "none"}

            def write_roles(power_on):
                shutil.rmtree(out / "runs", ignore_errors=True)
                for role, rec in zip(stage_d.ROLES, (driven, control, probe)):
                    rdir = out / "runs" / rom_sha[:12] / role
                    rdir.mkdir(parents=True)
                    extra = {"rom_sha256": rom_sha} | ({"power_on": power_on} if power_on is not None else {})
                    stage_d.write_json(rdir / "run.json", rec | extra)

            # Booted records without power_on metadata are refused before reuse under --default-pak.
            write_roles(None)
            with mock.patch.object(stage_d, "capture", side_effect=AssertionError("captured")), \
                    mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    self.assertRaisesRegex(SystemExit, "no power_on metadata"):
                stage_d.main(["--out", str(out), "run", "--default-pak", "no-save"])
            self.assertFalse((out / stage_d.DEFAULT_PAK_PIN).exists())

            # Existing save-free record with accessory="none" is refused under --default-pak no-save.
            write_roles(save_free_none)
            with mock.patch.object(stage_d, "capture", side_effect=AssertionError("captured")), \
                    mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    self.assertRaisesRegex(SystemExit, "conflicts with --default-pak no-save"):
                stage_d.main(["--out", str(out), "run", "--default-pak", "no-save"])
            self.assertFalse((out / stage_d.DEFAULT_PAK_PIN).exists())

            # Same record is accepted and pinned under --default-pak none.
            with mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    contextlib.redirect_stdout(io.StringIO()):
                stage_d.main(["--out", str(out), "run", "--default-pak", "none"])
            self.assertEqual(json.loads((out / "summary.json").read_text())["default_pak"], "none")

            # Switching the bound --out to --default-pak no-save is refused before any capture.
            with mock.patch.object(stage_d, "capture", side_effect=AssertionError("captured")), \
                    mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    self.assertRaisesRegex(SystemExit, "bound to --default-pak none"):
                stage_d.main(["--out", str(out), "run", "--default-pak", "no-save"])

            # Fresh out: save-free with blank pak and cart-RAM with none both pass under no-save,
            # while save-free with blank pak is refused under --default-pak none.
            (out / stage_d.DEFAULT_PAK_PIN).unlink()
            write_roles(save_free_blank)
            with mock.patch.object(stage_d, "capture", side_effect=AssertionError("captured")), \
                    mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    self.assertRaisesRegex(SystemExit, "conflicts with --default-pak none"):
                stage_d.main(["--out", str(out), "run", "--default-pak", "none"])
            with mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    contextlib.redirect_stdout(io.StringIO()):
                stage_d.main(["--out", str(out), "run", "--default-pak", "no-save"])
            self.assertEqual(json.loads((out / "summary.json").read_text())["default_pak"], "no-save")

            write_roles(sram_none)
            with mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    contextlib.redirect_stdout(io.StringIO()):
                stage_d.main(["--out", str(out), "run", "--default-pak", "no-save"])
            self.assertTrue(json.loads((out / "verdicts.json").read_text())[rom_sha]["d2"])

    def test_the_probes_refusal_is_a_harness_failure_only_in_a_scripted_run(self):
        self.assertEqual(self.settled(stage_d.HARNESS_FAILURE_EXIT),
                         {"schema": stage_d.RUN_SCHEMA, "crash": None, "harness_failure": "why"})
        self.assertIn("panicked", self.settled(stage_d.UNHOOKED_PANIC_EXIT)["harness_failure"])
        for rc in (stage_d.HARNESS_FAILURE_EXIT, stage_d.UNHOOKED_PANIC_EXIT, 143):
            _, run = self.capture(rc)
            self.assertEqual(run["crash"]["location"], f"exit:{rc}")

    def test_a_probe_stopped_from_outside_is_a_harness_failure_and_a_fault_is_a_crash(self):
        # A background job or nohup ignores some of these, and a child would inherit that.
        for number in (1, 2, 15):
            self.addCleanup(stage_d.signal.signal, number, stage_d.signal.signal(number, lambda *_: None))
        # As the slot wrapper reports a signal, and as an unwrapped probe does.
        for name, number in (("HUP", 1), ("INT", 2), ("KILL", 9), ("TERM", 15)):
            for end in (128 + number, f"kill -{name} $$"):
                with self.subTest(end=end):
                    self.assertIn("stopped from outside", self.settled(end)["harness_failure"])
        for end, location in ((139, "exit:139"), ("kill -SEGV $$", "exit:-11"), ("kill -ABRT $$", "exit:-6"),
                              (134, "exit:134"), (128 + stage_d.signal.SIGBUS, f"exit:{128 + stage_d.signal.SIGBUS}"),
                              (3, "exit:3"), (4, "exit:4")):
            with self.subTest(end=end):
                self.assertEqual(self.settled(end)["crash"]["location"], location)
        for rc in (0, 1, 2, 255):
            with self.subTest(rc=rc):
                self.assertIn("left no record", self.settled(rc)["harness_failure"])

    def test_the_runners_own_wall_limit_is_a_harness_failure(self):
        with mock.patch.object(stage_d, "RUN_SLOT_WAIT_SECS", 0):
            run = self.settled("exec sleep 30", cap_secs=0.05)
            self.assertIn("wall-clock limit", run["harness_failure"])
            _, generic = self.capture("exec sleep 30", cap_secs=0.05)
        self.assertEqual(generic, {"schema": stage_d.RUN_SCHEMA, "timed_out": True, "crash": None, "wall_timeout": True})

    def test_a_record_from_a_probe_that_was_then_stopped_keeps_only_its_crash(self):
        done = self.scripted(run(animated(FPS), polls=[0] * FPS))
        crashed = done | {"crash": {"location": "tools/x/src/y.rs:1:1", "message": "m", "field": 0}}
        source = self.tmp / "record.json"
        # The probe's --out-dir follows its flag in the arguments `sh` gets.
        write = f'while [ "$1" != --out-dir ]; do shift; done; cat "{source}" > "$2/run.json"; '
        for record, rc, kept in ((done, 0, True), (done, 139, True), (done, 143, False), (crashed, 143, True)):
            with self.subTest(rc=rc, crash=record["crash"]):
                source.write_text(json.dumps(record))
                got = self.settled(write + f"exit {rc}")
                if kept:
                    self.assertEqual(got, record)
                else:
                    self.assertEqual(set(got), {"schema", "crash", "harness_failure", "rom_sha256", "field_script",
                                                "power_on", "timing_stamp"})
                    self.assertTrue(stage_d.field_script_matches(got, self.binding()))
        source.write_text(json.dumps(done))
        with mock.patch.object(stage_d, "RUN_SLOT_WAIT_SECS", 0):
            self.assertIn("wall-clock limit", self.settled(write + "exec sleep 30", cap_secs=0.1)["harness_failure"])

    def scored(self, *records):
        """The one row and the summary of these roles; None leaves a role out."""
        shutil.rmtree(self.out / "runs", ignore_errors=True)
        self.put(*records)
        self.main("analyze")
        self.assertNotIn(self.PRIVATE, (self.out / "script-verdicts.json").read_text())
        return self.result("script-verdicts.json")[self.ROM], self.result("script-summary.json")

    def test_a_run_without_every_role_it_needs_is_never_scored(self):
        self.bind(self.table)
        driven, control, probe = (self.scripted(r) for r in Verdicts().full_play())
        late_crash = {"crash": {"location": "tools/x/src/y.rs:1:1", "message": "m", "field": N - 1}}
        for records, missing in (((), "driven"), ((None, control, probe), "driven"), ((driven,), "control"),
                                 ((driven, None, probe), "control"), ((driven, control), "probe"),
                                 ((driven | late_crash, control), "probe")):
            with self.subTest(missing=missing, given=len(records)):
                row, summary = self.scored(*records)
                self.assertEqual(row, {"field_script": self.binding(), "harness_failure": f"the {missing} run is missing"})
                self.assertEqual(summary["harness_failures"], 1)
                self.assertEqual(summary["script_assisted_by_seconds"], {})

    def test_roles_that_were_never_needed_are_not_missing(self):
        self.bind(self.table)
        driven, control, _ = (self.scripted(r) for r in Verdicts().full_play())
        crash = {"location": "tools/x/src/y.rs:1:1", "message": "m", "field": 0}
        early = self.scripted(run(driven["trace"]["frame"][:N // 2], holds=driven["trace"]["holds"], crash=crash))
        ignored = control | {"trace": control["trace"] | {"frame": driven["trace"]["frame"][:len(control["trace"]["frame"])]}}
        for records, blocker in ((({"schema": stage_d.RUN_SCHEMA, "crash": crash},), "crash:tools/x/src/y.rs:1"),
                                 ((early, control), "late_crash:tools/x/src/y.rs:1"),
                                 ((driven, ignored), "input_ignored"),
                                 ((self.scripted(run(animated(N))),), "no_delivered_input")):
            with self.subTest(blocker=blocker):
                row, summary = self.scored(*records)
                self.assertEqual(row["verdict"]["blocker"], blocker)
                self.assertEqual(summary["harness_failures"], 0)

    def test_only_the_host_clock_makes_a_timeout_a_harness_failure(self):
        self.bind(self.table)
        roles = [self.scripted(r) for r in Verdicts().full_play()]
        for index, role in enumerate(stage_d.ROLES):
            for cap_kind in ("wall", "thread_cpu"):
                with self.subTest(role=role, cap_kind=cap_kind):
                    records = list(roles)
                    records[index] = records[index] | {"timed_out": True, "cap_kind": cap_kind}
                    row, _ = self.scored(*records)
                    if cap_kind == "wall":
                        self.assertEqual(row.get("harness_failure"), f"the {role} run was stopped by the wall clock")
                    else:
                        self.assertIn("timeout", row["verdict"]["blocker"])

    def test_out_is_bound_to_one_table_or_to_none(self):
        self.assertIsNone(self.bind(None))
        self.assertEqual(self.files(), set(), "a generic run writes no binding")
        pin = self.bind(self.table)
        self.assertEqual(pin.read_bytes(), self.table.read_bytes())
        self.assertEqual(self.bind(self.table), pin)
        other = self.tmp / "other.json"
        other.write_bytes(self.table.read_bytes() + b"\n")  # as valid, but not the same table
        for other, why in ((None, "holds a"), (other, "bound to another"), (self.tmp / "absent.json", "unreadable")):
            with self.subTest(why=why), self.assertRaisesRegex(SystemExit, why):
                self.bind(other)
        self.assertIn("--field-scripts", self.refuse_run())
        manifest = self.tmp / "m.json"
        manifest.write_text(json.dumps({"schema": save_manifest.SCHEMA, "source_digest": "a" * 64, "rows": []}))
        self.assertIn("--field-scripts", self.refuse_run("--save-manifest", str(manifest)))
        self.assertEqual(self.files(), {"field-scripts.json"})

    def test_a_generic_or_declared_hardware_out_is_refused(self):
        self.put(run(animated(FPS)))
        self.assertIn("neutral runs", self.refuse_run("--field-scripts", str(self.table)))
        self.assertEqual(self.files(), set())
        (self.out / stage_d.SAVE_MANIFEST_PIN).write_text("{}")
        self.assertIn("--save-manifest", self.refuse_run("--field-scripts", str(self.table)))

    def test_other_players_and_repeats_are_refused(self):
        table = str(self.table)
        for extra in (["--policy", "p"], ["--save-manifest", "m"], ["--default-pak", "no-save"]):
            self.assertIn("replaces the generic player", self.refuse_run("--field-scripts", table, *extra))
        self.assertIn("given twice", self.refuse_run("--field-scripts", table, "--field-scripts", table))
        self.assertEqual(self.files(), set())

    def test_a_script_without_a_timing_stamp_is_refused_before_a_capture(self):
        unstamped = {k: v for k, v in self.entry().items() if k != "timing_stamp"}
        for entry in (unstamped, self.entry(timing_stamp=None)):
            table = self.write_doc("t.json", {"schema": field_scripts.SCHEMA, "scripts": {self.ROM: entry}})
            why = self.refuse_run("--field-scripts", str(table))
            self.assertIn(f"{self.ROM[:12]}: the script has no timing stamp; make it again from a run of this build", why)
        old = self.write_doc("v1.json", {"schema": "fn64.field-scripts.v1", "scripts": {self.ROM: unstamped}})
        self.assertIn("fn64.field-scripts.v1 has no timing stamps", self.refuse_run("--field-scripts", str(old)))
        self.assertEqual(self.files(), set())

    def test_a_record_under_another_stamp_than_its_script_is_never_scored(self):
        self.bind(self.table)
        roles = [self.scripted(r) for r in Verdicts().full_play()]
        for index in range(3):
            for stamp in (STAMP | {"timing_revision": "issue"}, None):
                records = list(roles)
                records[index] = records[index] | {"timing_stamp": stamp}
                with self.subTest(index=index, stamp=stamp):
                    self.put(*records)
                    with self.assertRaisesRegex(SystemExit, "other input"):
                        self.main("analyze")
        self.put(*roles)
        self.main("analyze")

    def test_a_record_that_began_otherwise_than_its_script_says_is_never_scored(self):
        saved = self.saved()
        for start, began, others in (
                (self.BLANK, self.BEGAN, ({"save": {"sha256": "1" * 64}}, {"accessory": "blank"},
                                          {"accessory": "rumble"}, {"save_type": "disk"}, {"save_type": None})),
                (self.BLANK | {"save_type": "none"}, self.BEGAN | {"save_type": "None"},
                 ({"save_type": "SramBanked"}, {"accessory": "rumble"}, {"save_type": None})),
                (saved, {"save_type": "Eeprom4k", "save": {"sha256": saved["save"]["sha256"]}, "accessory": "none"},
                 ({"save": "blank"}, {"save": {"sha256": "1" * 64}}, {"save_type": "SramBanked"}, {"save_type": "None"}))):
            table = self.write_table("t.json", start=start)
            self.table_id = hashlib.sha256(table.read_bytes()).hexdigest()
            (self.out / stage_d.FIELD_SCRIPTS_PIN).unlink(missing_ok=True)
            shutil.rmtree(self.out / "runs", ignore_errors=True)
            self.bind(table)
            record = field_scripts.Start(start, self.ROM).record
            roles = [self.scripted(r, start=record) | {"power_on": began} for r in Verdicts().full_play()]
            self.put(*roles)
            self.main("analyze")
            for power_on in (*(began | other for other in others), None):
                with self.subTest(power_on=power_on), self.assertRaisesRegex(SystemExit, "other input"):
                    self.put(roles[0], roles[1] | {"power_on": power_on}, roles[2])
                    self.main("analyze")

    def test_a_wrong_game_script_or_length_is_refused_before_a_capture(self):
        for fields in (N - FPS, N - 1, N + 1):
            why = self.refuse_run("--field-scripts", str(self.write_table("short.json", fields=fields)))
            self.assertIn("whole seconds", why)
        self.refuse_run("--field-scripts", str(self.write_table("digest.json", sha256="0" * 64)))
        self.rom.write_bytes(self.IMAGE + b"\0" * 4)
        self.assertIn("no script for ROM", self.refuse_run("--field-scripts", str(self.table)))
        # Nothing is bound yet, so the corrected table can use the same --out.
        self.assertEqual(self.files(), set())
        self.rom.write_bytes(self.IMAGE)
        self.bind(self.table)

    def test_a_wrong_starting_file_is_refused_before_a_capture(self):
        good = self.saved()
        for start, why in ((good | {"save": good["save"] | {"sha256": "0" * 64}}, "not the table's"),
                           (good | {"save_type": "sram"}, "the device has 32768"),
                           (good | {"save": good["save"] | {"path": str(self.tmp / "absent")}}, "unreadable"),
                           ({k: v for k, v in good.items() if k != "accessory"}, "missing field")):
            with self.subTest(why=why):
                self.assertIn(why, self.refuse_run("--field-scripts", str(self.write_table("t.json", start=start))))
        self.assertEqual(self.files(), set())
        self.bind(self.write_table("t.json", start=good))

    @unittest.skipIf(os.name == "nt", "needs hard links and symlinks")
    def test_a_starting_file_the_run_would_write_over_is_refused_and_kept(self):
        start = self.saved()
        file = Path(start["save"]["path"])
        data, role = file.read_bytes(), self.out / "runs" / self.ROM[:12] / "driven"
        named, inside = self.out / "summary.json", self.out / "kept" / "a.sav"
        for name, place, path in (
                ("scratch", lambda: os.link(file, self.out / "field-scripts.tmp"), file),
                ("result", lambda: (self.out / "script-summary.json").symlink_to(file), file),
                ("role", lambda: (role.mkdir(parents=True), os.link(file, role / "stderr.log")), file),
                ("named", lambda: named.write_bytes(data), named),
                ("inside", lambda: (inside.parent.mkdir(), inside.write_bytes(data)), inside)):
            for key in ("save", "accessory"):
                with self.subTest(name=name, key=key):
                    place()
                    given = {"path": str(path), "sha256": start["save"]["sha256"]}
                    table = self.write_table("t.json", start=(start if key == "save" else self.BLANK) | {key: given})
                    before = sorted(self.out.rglob("*"))
                    self.assertIn("is the same file as one there", self.refuse_run("--field-scripts", str(table)))
                    # Bound by hand, it is refused before anything is scored too.
                    shutil.copy(table, self.out / stage_d.FIELD_SCRIPTS_PIN)
                    with self.assertRaisesRegex(SystemExit, "same file as one there"):
                        self.main("analyze")
                    (self.out / stage_d.FIELD_SCRIPTS_PIN).unlink()
                    self.assertEqual((sorted(self.out.rglob("*")), path.read_bytes()), (before, data))
                    for made in (self.out / "field-scripts.tmp", self.out / "script-summary.json", named):
                        made.unlink(missing_ok=True)
                    for made in ("runs", "kept"):
                        shutil.rmtree(self.out / made, ignore_errors=True)

    def test_a_starting_file_that_cannot_be_looked_up_is_refused_without_its_path(self):
        start = self.saved()
        blocked = {"path": str(Path(start["save"]["path"]) / "a.sav"), "sha256": start["save"]["sha256"]}
        for key, what in (("save", "starting save"), ("accessory", "Controller Pak")):
            with self.subTest(key=key):
                table = self.write_table("t.json", start=(start if key == "save" else self.BLANK) | {key: blocked})
                refused = f"{what} {self.ROM[:12]} is unreadable: "
                self.assertIn(refused, self.refuse_run("--field-scripts", str(table)))
                shutil.copy(table, self.out / stage_d.FIELD_SCRIPTS_PIN)
                with self.assertRaises(SystemExit) as why:
                    self.main("analyze")
                self.assertIn(refused, str(why.exception))
                self.assertNotIn(self.PRIVATE, str(why.exception))
                (self.out / stage_d.FIELD_SCRIPTS_PIN).unlink()

    @unittest.skipIf(os.name == "nt", "needs hard links")
    def test_a_scratch_file_left_there_is_replaced_not_written_into(self):
        kept = self.tmp / "kept"
        kept.write_text("kept")
        os.link(kept, self.out / "field-scripts.tmp")
        os.link(kept, self.out / "x.json.tmp")
        self.bind(self.table)
        stage_d.write_json(self.out / "x.json", {"a": 1})
        self.assertEqual(kept.read_text(), "kept")
        self.assertEqual(self.files(), {stage_d.FIELD_SCRIPTS_PIN, "x.json"})
        self.assertEqual(self.result("x.json"), {"a": 1})

    def test_resume_checks_old_records_before_it_captures(self):
        self.bind(self.table)
        generic = run(animated(FPS), polls=[0] * FPS) | {"rom_sha256": self.ROM}
        for old in (generic, self.scripted(generic, script_sha256="0" * 64)):
            self.put(old)
            self.assertIn("other input", self.refuse_run("--field-scripts", str(self.table)))

    def test_no_refusal_names_a_path(self):
        """`refuse_run` checks the text; every path here holds the private name."""
        good = json.loads(self.table.read_text())
        absent, planted = str(self.tmp / "absent.json"), f"/{self.PRIVATE}.json"
        tables = [self.write_table(f"{i}.json", **change) for i, change in enumerate((
            {"path": absent}, {"path": str(self.tmp)}, {"path": f"/{self.PRIVATE}\0.json"},
            {"path": f"/{self.PRIVATE}\ud800.json"}, {"path": f"{self.PRIVATE}.json"}, {"field_clock": planted},
            {"sha256": planted}, {"fields": planted}, {planted: 1}))]
        tables += [self.write_doc(f"doc-{i}.json", good | change) for i, change in enumerate((
            {"schema": planted}, {planted: 1}, {"scripts": {planted: self.entry()}}, {"scripts": {self.ROM: planted}}))]
        for table in [*tables, absent, self.tmp]:
            with self.subTest(table=Path(table).name):
                self.assertIn("--field-scripts: ", self.refuse_run("--field-scripts", str(table)))
        for rom, why in ((absent, "unreadable"), (self.tmp, "unreadable"), (self.table, "not a ROM"),
                         (f"/{self.PRIVATE}\0", "null")):
            with self.subTest(rom=why):
                self.select(rom)
                self.assertIn(f"ROM {self.ROM[:12]}", self.refuse_run("--field-scripts", str(self.table)))
        self.assertEqual(self.files(), set())
        self.select(self.rom)
        self.bind(self.table)
        self.rom.unlink()
        with self.assertRaises(SystemExit) as why:
            self.main("analyze")
        self.assertIn(f"ROM {self.ROM[:12]} is unreadable", str(why.exception))
        self.assertNotIn(self.PRIVATE, str(why.exception))

    @unittest.skipIf(os.name == "nt", "needs symlinks")
    def test_a_symlinked_table_or_script_is_refused(self):
        def link(name, target):
            (self.tmp / name).symlink_to(target)
            return self.tmp / name
        targets = {"file": None, "dangling": self.tmp / "absent", "directory": self.tmp}
        for name, target in targets.items():
            with self.subTest(target=name):
                table = link(f"table-{name}", target or self.table)
                self.assertIn("table is a symlink", self.refuse_run("--field-scripts", str(table)))
                script = link(f"script-{name}", target or self.script)
                table = self.write_table(f"to-{name}.json", path=str(script))
                self.assertIn(f"script {self.ROM[:12]} is a symlink", self.refuse_run("--field-scripts", str(table)))
        self.select(link("rom", self.rom))
        pin = self.bind(self.table)
        # The bound copy is held to the same rule, and a broken one still marks the directory.
        for target in (self.table, self.tmp / "absent"):
            pin.unlink()
            pin.symlink_to(target)
            self.refuse_run("--field-scripts", str(self.table))
            for argv in (("analyze",), ("scoreboard", "--summary-json", "board.json")):
                with self.subTest(target=target.name, command=argv[0]), self.assertRaises(SystemExit):
                    self.main(*argv)
            self.assertIn("holds a --field-scripts run", self.refuse_run())

    def long_table(self, fields):
        """Bind a script of this many fields to the ROM; returns its table."""
        self.script.write_text(json.dumps([[0, 0, 0]] * fields))
        self.script_id = hashlib.sha256(self.script.read_bytes()).hexdigest()
        table = self.write_table("long.json", fields=fields)
        self.table_id = hashlib.sha256(table.read_bytes()).hexdigest()
        return table

    def test_a_scripted_run_is_as_long_as_its_script(self):
        table = self.long_table(4 * N)
        with mock.patch.object(stage_d, "rom_pipeline") as pipeline, \
                mock.patch.object(stage_d, "run_slot_prefix", return_value=[]):
            self.main("run", "--field-scripts", str(table))
        used = pipeline.call_args.args[2]
        self.assertEqual(used, CRIT | {"driven_s": 4 * CRIT["driven_s"]})
        asked = {}
        roles = dict(zip(stage_d.ROLES, Verdicts().full_play(4 * N)))
        stage_d.replay(used, lambda role, seconds, mute: asked.update({role: (seconds, mute)}) or roles[role])
        self.assertEqual(asked, {"driven": (720, None), "control": (90, 0), "probe": (120, 100)})

        with mock.patch.object(stage_d, "rom_pipeline") as pipeline, \
                mock.patch.object(stage_d, "run_slot_prefix", return_value=[]):
            other = self.tmp / "generic"
            other.mkdir()
            shutil.copy(self.out / "selection.json", other)
            with contextlib.redirect_stdout(io.StringIO()):
                stage_d.main(["--out", str(other), "run"])
        self.assertEqual(pipeline.call_args.args[2], CRIT)

    def test_a_longer_run_gets_a_processor_limit_in_proportion(self):
        def limits(fields, *argv):
            """What each role is captured with, from the command line on. No fields: a generic run."""
            out = Path(tempfile.mkdtemp(dir=self.tmp))
            shutil.copy(self.out / "selection.json", out)
            if fields is not None:
                argv = ("--field-scripts", str(self.long_table(fields)), *argv)
            roles = dict(zip(stage_d.ROLES, Verdicts().full_play(fields or N)))
            seen = {}

            def capture(args, _gate, _rom, root, *_):
                seen[root.name] = args.cap_secs
                return roles[root.name]
            with mock.patch.object(stage_d, "capture", side_effect=capture), \
                    mock.patch.object(stage_d, "run_slot_prefix", return_value=[]), \
                    contextlib.redirect_stdout(io.StringIO()):
                stage_d.main(["--out", str(out), "run", *argv])
            return [seen[role] for role in ("driven", "control", "probe")]
        self.assertEqual(limits(None), [900, 900, 900])
        self.assertEqual(limits(10_800), [900, 900, 900])
        self.assertEqual(limits(10_860), [905, 900, 900])
        self.assertEqual(limits(43_200), [3600, 900, 900])
        self.assertEqual(limits(54_000), [4500, 900, 900])
        # Given, it is the limit of every run, even when it is the usual number.
        self.assertEqual(limits(43_200, "--cap-secs", "1200"), [1200, 1200, 1200])
        self.assertEqual(limits(43_200, "--cap-secs", "900"), [900, 900, 900])
        self.assertEqual(limits(None, "--cap-secs", "1200"), [1200, 1200, 1200])

    def test_a_script_may_be_15_minutes_long_and_no_longer(self):
        for fields in (54_001, 54_060):
            self.assertIn("fields", self.refuse_run("--field-scripts", str(self.long_table(fields))))
        self.assertEqual(self.files(), set())
        table = self.long_table(54_000)
        with mock.patch.object(stage_d, "rom_pipeline") as pipeline, \
                mock.patch.object(stage_d, "run_slot_prefix", return_value=[]):
            self.main("run", "--field-scripts", str(table))
        self.assertEqual(pipeline.call_args.args[2]["driven_s"], 900)

    def test_a_long_script_is_scored_over_its_own_length(self):
        self.bind(self.long_table(4 * N))
        long = [self.scripted(r, fields=4 * N) for r in Verdicts().full_play(4 * N)]
        row, summary = self.scored(*long)
        self.assertEqual((row["script_seconds"], row["verdict"]["fields"], row["verdict"]["d2"]), (720, 4 * N, True))
        self.assertEqual(set(summary["script_assisted_by_seconds"]), {"720"})
        # What passes at 180 s does not pass here.
        short = self.scripted(Verdicts().full_play()[0], fields=4 * N)
        verdict = self.scored(short, *long[1:])[0]["verdict"]
        self.assertEqual((verdict["d0"], verdict["d2"], verdict["blocker"]), (False, False, "short_run"))
        # The late checks look at the end of the long run.
        frozen = json.loads(json.dumps(long[0]))
        frozen["trace"]["flags"][-60 * FPS:] = [2] * (60 * FPS)
        frozen["trace"]["frame"][-60 * FPS:] = ["still"] * (60 * FPS)
        self.assertIn("static_screen", self.scored(frozen, *long[1:])[0]["verdict"]["d2_failed"])

    def add_rom(self, tail: bytes) -> str:
        """Select one more game; returns its key."""
        image = self.IMAGE + tail * 4
        rom = hashlib.sha256(image).hexdigest()
        path = self.tmp / f"{rom[:12]}.z64"
        path.write_bytes(image)
        self.sel.append({"sha256": rom, "path": str(path)})
        (self.out / "selection.json").write_text(json.dumps({"roms": self.sel}))
        return rom

    def saved(self, data=b"\1" * 512):
        """A `start` with a file for the cartridge save."""
        save = self.tmp / "start.sav"
        save.write_bytes(data)
        return self.BLANK | {"save_type": "eeprom4k",
                             "save": {"path": str(save), "sha256": hashlib.sha256(data).hexdigest()}}

    def test_passes_of_different_lengths_or_starts_are_never_pooled(self):
        rom, saved = self.add_rom(b"\0"), self.add_rom(b"\2")
        script = self.tmp / "other-rows.json"
        script.write_text(json.dumps([[0, 0, 0]] * 2 * N))
        entry = self.entry(path=str(script), sha256=hashlib.sha256(script.read_bytes()).hexdigest(), fields=2 * N)
        table = self.write_doc("three.json", {"schema": field_scripts.SCHEMA, "scripts": {
            self.ROM: self.entry(start=self.BLANK | {"accessory": "rumble"}), rom: entry,
            saved: self.entry(start=self.saved())}})
        self.bind(table)
        expected = stage_d.check_field_scripts(self.out, self.sel, CRIT)
        for key, fields in ((self.ROM, N), (rom, 2 * N), (saved, N)):
            for role, record in zip(stage_d.ROLES, Verdicts().full_play(fields)):
                root = self.out / "runs" / key[:12] / role
                root.mkdir(parents=True)
                start = expected[key]["start"]
                began = start | {"save_type": "Eeprom4k" if start["save_type"] == "eeprom4k" else "FlashRam"}
                (root / "run.json").write_text(json.dumps(record | {"rom_sha256": key, "field_script": expected[key],
                                                                   "timing_stamp": STAMP, "power_on": began}))
        self.main("analyze")
        summary = self.result("script-summary.json")
        passes = lambda key: {s: c["d2_sustained_play"] for s, c in summary[key].items()}  # noqa: E731
        self.assertEqual(passes("script_assisted_by_seconds"), {"180": 1, "360": 1})
        self.assertEqual(passes("script_assisted_from_save_by_seconds"), {"180": 1})
        starts = {key: script["start"] for key, script in summary["field_scripts"].items()}
        self.assertEqual(starts[rom[:12]], self.BLANK)
        self.assertEqual(set(starts[saved[:12]]["save"]), {"sha256"}, "the file's path is private")
        self.assertNotIn("driven_s", summary["criteria"])

    def test_a_run_captures_with_the_pinned_table(self):
        seen = []
        with mock.patch.object(stage_d, "rom_pipeline", side_effect=lambda args, *_: seen.append(args.field_scripts)), \
                mock.patch.object(stage_d, "run_slot_prefix", return_value=[]):
            self.main("run", "--field-scripts", str(self.table))
        self.assertEqual(seen, [self.out / stage_d.FIELD_SCRIPTS_PIN])

    def test_a_record_with_other_input_is_refused(self):
        generic = run(animated(FPS), polls=[0] * FPS) | {"rom_sha256": self.ROM}
        self.put(generic)
        self.main("analyze")
        self.assertEqual(self.files(), {"verdicts.json", "summary.json"})
        for stray in (self.scripted(generic), generic | {"harness_failure": "why"}, generic | {"field_script": None}):
            self.put(stray)
            with self.assertRaises(SystemExit):
                self.main("analyze")
        (self.out / stage_d.FIELD_SCRIPTS_PIN).write_bytes(self.table.read_bytes())
        crash = {"crash": {"location": "tools/x/src/y.rs:1:1", "message": "m", "field": 0}}
        for good in (self.scripted(generic), self.scripted(generic) | crash | {"rom_sha256": None},
                     {"schema": stage_d.RUN_SCHEMA} | crash):
            self.put(good)
            self.main("analyze")
        bad = [generic, self.scripted(generic) | {"rom_sha256": "0" * 64}, self.scripted(generic) | {"rom_sha256": None},
               self.scripted(generic, extra=1), self.scripted(generic, fields=float(N))]
        bad += [self.scripted(generic, **{field: value}) for field in self.binding() for value in (None, "0" * 64, 1)]
        for record in bad:
            self.put(record)
            with self.subTest(binding=record.get("field_script")), self.assertRaises(SystemExit):
                self.main("analyze")

    # As the probe writes them, with and without a trace, and with the shift's own field taken out.
    SHIFTED = "fn64.stage-d.clock-shifted-run.v1"
    UNCHECKED = "fn64.stage-d.unchecked-stamp-run.v1"

    def diagnostic(self, record):
        marked = record | {"schema": self.SHIFTED, "policy_sha256": "clock-shift-7:" + "a" * 64}
        bare = {"schema": self.SHIFTED, "crash": {"location": "tools/x/src/y.rs:1:1", "message": "m", "field": None}}
        failed = {"schema": self.SHIFTED, "rom_sha256": self.ROM, "crash": None, "harness_failure": "why"}
        unchecked = record | {"schema": self.UNCHECKED, "policy_sha256": "unchecked-stamp:" + "a" * 64}
        return [marked | {"diag_clock_shift": {"ticks": 7, "entry_count": 7}}, marked, bare, failed, unchecked]

    def test_a_record_with_a_shifted_clock_or_an_unchecked_stamp_is_never_scored(self):
        generic = [r | {"rom_sha256": self.ROM} for r in Verdicts().full_play()]
        scripted = [self.scripted(r) for r in generic]
        for roles in (generic, scripted):
            if roles is scripted:
                (self.out / stage_d.FIELD_SCRIPTS_PIN).write_bytes(self.table.read_bytes())
            for index, role in enumerate(stage_d.ROLES):
                for record in self.diagnostic(roles[index]):
                    records = [*roles[:index], record, *roles[index + 1:]]
                    with self.subTest(role=role, keys=sorted(record), scripted=roles is scripted):
                        with self.assertRaises(stage_d.UnknownRun):
                            stage_d.verdict(*records, CRIT)
                        self.put(*records)
                        with self.assertRaisesRegex(SystemExit, f"{self.ROM[:12]}/{role}/run.json is not a "):
                            self.main("analyze")
        self.assertEqual(self.files(), {stage_d.FIELD_SCRIPTS_PIN})
        # The same records as ordinary runs are ordinary results.
        self.put(*scripted)
        self.main("analyze")
        self.assertTrue(stage_d.verdict(*generic, CRIT)["d2"])

    def test_a_diagnostic_record_stops_a_resume_before_any_capture(self):
        driven = run(animated(N), holds=press_schedule(300, N, 120)) | {"rom_sha256": self.ROM}
        manifest = self.tmp / "m.json"
        manifest.write_text(json.dumps({"schema": save_manifest.SCHEMA, "source_digest": "a" * 64, "rows": []}))
        for flags, pin, source in (([], None, None), (["--field-scripts"], stage_d.FIELD_SCRIPTS_PIN, self.table),
                                   (["--save-manifest"], stage_d.SAVE_MANIFEST_PIN, manifest)):
            if pin is not None:
                (self.out / pin).write_bytes(source.read_bytes())
                flags = [*flags, str(source)]
            for record in self.diagnostic(driven):
                with self.subTest(flags=flags[:1], keys=sorted(record)):
                    self.put(record)
                    self.assertIn("never resumed or scored", self.refuse_run(*flags))
                    self.assertEqual([p.name for p in (self.out / "runs" / self.ROM[:12]).iterdir()], ["driven"])
            if pin is not None:
                (self.out / pin).unlink()

    def test_the_table_is_read_as_strictly_as_the_probe_reads_it(self):
        good = json.loads(self.table.read_text())
        field_scripts.Table(json.dumps(good).encode())
        entries = [self.entry(**change) for change in (
            {"field_clock": "k10"}, {"field_clock": "shell"}, {"path": "a.json"}, {"path": "/a\0"}, {"path": "/\ud800"}, {"path": 1}, {"sha256": "A" * 64},
            {"sha256": None}, {"fields": 0}, {"fields": field_scripts.MAX_FIELDS + 1}, {"fields": True},
            {"fields": float(N)}, {"extra": 1}, {"timing_stamp": []}, {"timing_stamp": {}})]
        entries += [self.entry(timing_stamp=STAMP | change) for change in (
            {"protocol": "5"}, {"protocol": True}, {"protocol": -1}, {"protocol": 0x10000}, {"timing_revision": "a/b"},
            {"timing_revision": ""}, {"timing_revision": "a" * 33}, {"policy_digest": "1" * 63},
            {"raw_file_key": "A" * 12}, {"raw_file_key": None}, {"extra": 1})]
        entries += [{k: v for k, v in self.entry().items() if k != missing} for missing in field_scripts.ENTRY_FIELDS]
        bad = [good | {"scripts": {self.ROM: entry}} for entry in [*entries, [], None]]
        bad += [good | change for change in ({"schema": "fn64.field-scripts.v3"}, {"extra": 1}, {"scripts": []},
                                             {"scripts": {self.ROM.upper(): self.entry()}})]
        texts = [json.dumps(doc).encode() for doc in bad]
        row = f'"{self.ROM}": {json.dumps(self.entry())}'
        texts += [f'{{"schema": "{field_scripts.SCHEMA}", "scripts": {{{row}, {row}}}}}'.encode(),
                  json.dumps(good).encode("utf-16"), b"\xef\xbb\xbf" + json.dumps(good).encode(), b"{", b""]
        for text in texts:
            with self.subTest(text=text[:200]), self.assertRaises(field_scripts.TableError):
                field_scripts.Table(text)

    def test_file_sizes_are_checked_before_reading(self):
        huge = self.tmp / "huge.json"
        with huge.open("wb") as f:
            f.truncate(field_scripts.MAX_FILE_BYTES + 1)
        with mock.patch.object(Path, "open", side_effect=AssertionError("opened")), \
                self.assertRaises(field_scripts.TableError):
            field_scripts.read_bounded(huge, "table")
        self.refuse_run("--field-scripts", str(huge))
        self.assertEqual(self.files(), set())
        with self.assertRaisesRegex(field_scripts.TableError, "not a regular file"):
            field_scripts.read_bounded(self.tmp, "table")
        # A file that grows after the check.
        with mock.patch.object(Path, "lstat", return_value=self.table.lstat()), \
                self.assertRaisesRegex(field_scripts.TableError, "table is over"):
            field_scripts.read_bounded(huge, "table")


if __name__ == "__main__":
    unittest.main()
