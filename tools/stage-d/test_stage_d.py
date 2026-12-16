"""Unit tests for the Stage D verdict: python3 -m unittest tools/stage-d/test_stage_d.py"""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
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

    def busy_late_window(self):
        driven, control, _ = self.full_play()
        p = CRIT["probe_at_s"] * FPS
        probe = run(animated(p + CRIT["probe_len_s"] * FPS), holds=driven["trace"]["holds"], mute=p)
        return driven, control, probe, p

    def poke(self, probe, p, frames_after, polled=True):
        frames = probe["trace"]["frame"][:p] + frames_after
        polls = [1] * p + [1 if polled else 0] * len(frames_after)
        r = run(frames, polls=polls, holds=probe["trace"]["holds"], mute=p)
        r["poke_at"] = p
        return r

    def test_a_start_poke_that_changes_the_screen_marks_late_input_unused(self):
        driven, control, probe, p = self.busy_late_window()
        poke = self.poke(probe, p, probe["trace"]["frame"][p:p + 4] + ["paused"])
        v = stage_d.verdict(driven, control, probe, CRIT, poke)
        self.assertEqual((v["blocker"], v["poke"]), ("late_input_unused", "responds"))
        self.assertFalse(v["d2"])

    def test_a_start_poke_that_changes_nothing_keeps_late_input_ignored(self):
        driven, control, probe, p = self.busy_late_window()
        same = probe["trace"]["frame"][p:]
        v = stage_d.verdict(driven, control, probe, CRIT, self.poke(probe, p, same))
        self.assertEqual((v["blocker"], v["poke"]), ("late_input_ignored", "ignored"))
        v = stage_d.verdict(driven, control, probe, CRIT, self.poke(probe, p, same, polled=False))
        self.assertEqual((v["blocker"], v["poke"]), ("late_input_ignored", "not_read"))
        v = stage_d.verdict(driven, control, probe, CRIT)
        self.assertEqual((v["blocker"], v["poke"]), ("late_input_ignored", None))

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
        import argparse
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "driven"
            args = argparse.Namespace(policy=Path(tmp) / "p.toml", cap_secs=5, nice=10, ffmpeg=None,
                                      diag_census=False, run_slot=["sh", "-c", f"exit {stage_d.RUN_SLOT_BUSY_EXIT}"])
            got = stage_d.capture(args, stage_d.Gate(1, 1e9), Path(tmp) / "rom.z64", out_dir, 1.0, None, False)
            self.assertIsNone(got)
            self.assertFalse((out_dir / "run.json").exists())


if __name__ == "__main__":
    unittest.main()
