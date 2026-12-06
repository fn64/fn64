import hashlib
import importlib.util
import json
from pathlib import Path
import re
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import MagicMock, patch
from contextlib import redirect_stdout
from io import StringIO

spec = importlib.util.spec_from_file_location("playback", Path(__file__).with_name("check-wm2000-playback.py"))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)
HASH = "de" * 32


def fixture(scale="2x", pumps=4300, start_debt=None, route="match"):
    def beat(swap, count):
        return (f"[fn64-shell] present heartbeat: VI swap #{swap} (non-uniform, rgba_hash={swap:016x}); audio: "
                f"samples={count * 2} nonzero={count} callbacks={count} underrun_sample_slots=96 "
                f"dropped_sample_slots=0 guest/stream_hz=Some((32000, 48000)); present_cache: "
                f"successful_presents={count}")

    def geometry(phase, read, n):
        if route == "intro":
            return f"[fn64-geometry-playback] phase={phase} visible=1 occlusion_epoch=2"
        a, b, c = (n if scale == mode else 0 for mode in ("2x", "4x", "8x"))
        crop = hashlib.sha256(f"fixture-crop-{read}".encode()).hexdigest() if phase == "heartbeat" else "unmeasured"
        return (f"[fn64-geometry-playback] phase={phase} read={read} eligible=200 enhanced={a + b + c} "
                f"native=20 held=3 submitted_2x={a} submitted_4x={b} distinct_2x={a} distinct_4x={b} "
                f"visible=1 occlusion_epoch=2 stage_scale={scale[0]} stage_sha256={crop} "
                f"submitted_8x={c} distinct_8x={c}")

    swaps = list(range(0, pumps, 2))
    rows = ["[fn64-shell] loading ROM from /WM.app/Contents/Resources/rom/game.z64",
            "[fn64-stack] recompiler : rs (fn64-cpu-runtime)", "[fn64-stack] game : linked",
            "[fn64-shell] linked camera profile: Widescreen (WrestleMania 2000)",
            "[fn64-shell] presentation surface format: Bgra8UnormSrgb (srgb=true) from 4 offered",
            "[fn64-shell] audio output wired and host stream preactivated (cpal, guest 32000 Hz -> stream 48000 Hz stereo)",
            "[pump-census] RENDERER: wgpu"]
    if route == "match":
        rows.append(f"[fn64-route] schedule=/route sha256={gate.digest(gate.ROUTE)} phases=39")
    rows += [geometry("heartbeat", 1270, 2), beat(len(swaps)-65, 50)]
    if route == "match":
        rows.append("[fn64-route] consumed port=0 read=1500 buttons=0x0000")
    rows += [geometry("heartbeat", 1510, 6), beat(len(swaps)-5, 75)]
    if route == "match":
        rows.append("[fn64-route] final reads=[1515, 0, 0, 0] nonneutral_reads=[160, 0, 0, 0]")
    rows += [
            geometry("final", 1515, 9),
            f"[fn64-audio-playback] phase=final swap={len(swaps)} callbacks=80 underrun_sample_slots=96 "
            "dropped_sample_slots=0 stream_hz=48000",
            f"[fn64-present-cache] phase=final path=pump-census-window-complete mode=suppress requests={pumps} "
            "successful_presents=80 failed_presents=0",
            "[fn64-exit-diagnostic] path=pump-census-window-complete threads=8"]
    if scale != "1x" and route == "match":
        rows.append(f"[fn64-shell] presenting {scale} GPU geometry at {639*int(scale[0])}x{237*int(scale[0])}")
    rows += [f"[pump-seq] {i},3,1,{int(i % 2 == 0)},1,0,0,0,0,0,0,0,0,0,0" for i in range(pumps)]
    debt = [0 if start_debt is None else start_debt(i) for i in range(pumps)]
    starts = [i * 16 + d for i, d in enumerate(debt)]
    rows += [f"[wall-cadence-seq] {i},{starts[i]},{i*16},{starts[i+1]-starts[i]},{debt[i]},0,0,4,1,11,0"
             for i in range(pumps-1)]
    rows += [f"[wall-swap-seq] {i},{starts[i]-starts[i-2]}" for i in swaps[1:]]
    return "\n".join(rows) + "\n"


class Playback(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.out = Path(tmp.name)
        self.text = fixture()

    def save(self, text=None, scale="2x", start=1, **metadata):
        out = self.out / scale
        out.mkdir(exist_ok=True)
        log = out / "runtime.log"
        log.write_text(self.text if text is None else text)
        receipt = {"argv": ["/WM.app/Contents/MacOS/Launch", "--render-scale", scale, "--controller-replay", "/route"],
                   "runtime_sha256": HASH, "runtime_sha256_after": HASH, "runtime_log_sha256": gate.digest(log),
                   "started_ns": start, "finished_ns": start + 80_000_000_000, "exit_code": 0, **metadata}
        (out / "window.json").write_text(json.dumps(receipt))
        return out

    def grade(self, *dirs, scales=("2x",)):
        return gate.check(dirs, HASH, scales, 58, 100, 10, 0)

    def rejects(self, text, reason, **receipt):
        r = self.grade(self.save(text, **receipt))
        self.assertFalse(r["passed"])
        self.assertIn(reason, " ".join(r["windows"][0]["errors"]))

    def test_three_serial_windows_and_host_vs_guest_gap(self):
        paths = [self.save(fixture(scale), scale=scale, start=i * 90_000_000_000 + 1)
                 for i, scale in enumerate(gate.SCALES)]
        result = self.grade(*paths, scales=gate.SCALES)
        self.assertTrue(result["passed"], result)
        self.assertEqual(result["windows"][1]["match_geometry_delta"]["submitted_2x"], 7)
        # A long interval in which the title did not swap is a distinct event.
        log = self.text.replace("[wall-swap-seq] 2,32\n", "[wall-swap-seq] 2,128\n")
        r = self.grade(self.save(log))
        self.assertTrue(r["passed"])
        self.assertEqual(len(r["windows"][0]["guest_swap_gaps_over_100_ms"]), 1)

    def test_hash_scale_receipt_and_no_overlap(self):
        self.rejects(self.text, "hash differs", runtime_sha256_after="ff"*32)
        self.rejects(self.text.replace("/WM.app/Contents/Resources/rom/game", "/another/game"),
                     "did not load the ROM from the launched app")
        self.rejects(self.text, "does not match launch receipt", runtime_log_sha256="00"*32)
        self.rejects(self.text, "one explicit --render-scale",
                     argv=["/WM.app/Contents/MacOS/Launch", "--controller-replay", "/route"])
        r = self.grade(self.save(), self.save(fixture("4x"), scale="4x"), scales=("2x", "4x"))
        self.assertIn("overlapping", " ".join(r["errors"]))
        r = self.grade(self.save(), scales=("1x", "2x"))
        self.assertFalse(r["passed"])

    def test_raster_study_checks_the_active_renderer_settings(self):
        line = "[fn64-render-wgpu] FN64_PARALLEL_RASTER=1 (scanline threshold 4096 covered-range pixels)\n"
        requested = {"worker_settings": {"FN64_PARALLEL_RASTER": "1"},
                     "requested_raster_cutoff_pixels": "8192"}
        self.rejects(self.text + line, "requested 8192", **requested)
        self.rejects(self.text + line, "requested 8192",
                     worker_settings={"FN64_STUDY_RAW_CUTOFF": "8192"})
        self.rejects(self.text + line, "conflicting raster cutoffs",
                     worker_settings={"FN64_STUDY_RAW_CUTOFF": "8192"},
                     requested_raster_cutoff_pixels="4096")
        self.rejects(self.text, "missing raster settings", **requested)
        self.rejects(self.text + line + line, "ambiguous raster settings", **requested)
        self.rejects(self.text + line, "requested parallel raster 0",
                     worker_settings={"FN64_PARALLEL_RASTER": "0"})
        observed = self.grade(self.save(self.text + line))
        self.assertTrue(observed["passed"])
        self.assertEqual(observed["windows"][0]["observed_raster_settings"],
                         {"parallel": True, "cutoff_pixels": 4096})
        matched = self.grade(self.save(self.text + line.replace("4096", "8192"), **requested))
        self.assertTrue(matched["passed"])

    def test_worker_cpu_at_dmem_wait_uses_same_pump_and_preserves_missing_count(self):
        header = ("[raw-dpc] sequence: idx,completed_batches,dmem_dependency_ns,"
                  "later_graphics_and_dmem_ns,worker_wall_ns,worker_cpu_ns,worker_cpu_missing_batches\n")
        first = "[raw-dpc-seq] 0,1,9,0,200,100,0\n"
        second = "[raw-dpc-seq] 1,2,3,7,100,45,1\n"
        summary = gate.raw_worker_at_largest_dmem_wait(header + first + second, 2)
        self.assertEqual(summary["idx"], 1)
        self.assertEqual(summary["total_dmem_wait_ns"], 10)
        self.assertEqual(summary["worker_cpu_ns"], 45)
        self.assertEqual(summary["worker_cpu_missing_batches"], 1)
        missing_too_many = "[raw-dpc-seq] 1,2,3,7,100,45,3\n"
        for bad in (header + first, header + second + first, header + first + missing_too_many):
            with self.assertRaises(ValueError):
                gate.raw_worker_at_largest_dmem_wait(bad, 2)
        self.assertIsNone(gate.raw_worker_at_largest_dmem_wait("[raw-dpc] sequence: idx,worker_wall_ns\n", 2))
        self.assertIsNone(gate.raw_worker_at_largest_dmem_wait("", 2))

    def test_raw_worker_window_counts_completions_outside_pumps_and_closes(self):
        header = ("[raw-dpc] sequence: idx,dmem_dependency_ns,later_graphics_and_dmem_ns,completed_batches,"
                  "worker_wall_ns,worker_cpu_ns,worker_cpu_missing_batches,prior_interval_batches,"
                  "prior_interval_worker_wall_ns,prior_interval_worker_cpu_ns,"
                  "prior_interval_worker_cpu_missing_batches\n"
                  "[raw-dpc-seq] 0,0,0,1,10,7,0,4,40,28,1\n"
                  "[raw-dpc-seq] 1,9,0,0,0,0,0,3,30,21,1\n")
        window = ("[raw-dpc] window: scope,intervals,completed_batches,worker_wall_ns,worker_cpu_ns,"
                  "worker_cpu_missing_batches\n"
                  "[raw-dpc-window] pre_window,1,4,40,28,1\n"
                  "[raw-dpc-window] in_pumps,2,1,10,7,0\n"
                  "[raw-dpc-window] between_pumps,1,3,30,21,1\n"
                  "[raw-dpc-window] trailing,1,2,20,14,1\n"
                  "[raw-dpc-window] window,4,6,60,42,2\n"
                  "[raw-dpc-window] closing_cumulative,1,10,100,70,3\n")
        summary = gate.raw_worker_window(header + window, 2)
        self.assertEqual(summary["window"]["completed_batches"], 6)
        self.assertEqual(summary["between_pumps"]["worker_cpu_ns"], 21)
        self.assertAlmostEqual(summary["in_pump_batch_fraction"], 1 / 6)
        # The DMEM join keeps only its own pump's completions.
        worst = gate.raw_worker_at_largest_dmem_wait(header, 2)
        self.assertEqual((worst["idx"], worst["completed_batches"]), (1, 0))
        self.assertIsNone(gate.raw_worker_window(header, 2))
        for bad in (
            window.replace("closing_cumulative,1,10,", "closing_cumulative,1,11,"),
            window.replace("trailing,1,2,20,14,1", "trailing,1,3,20,14,1"),
            window.replace("between_pumps,1,3,30,21,1", "between_pumps,1,2,30,21,1")
                  .replace("window,4,6,", "window,4,5,").replace("closing_cumulative,1,10,", "closing_cumulative,1,9,"),
            window.replace("[raw-dpc-window] pre_window,1,4,40,28,1\n", ""),
            window.split("\n", 1)[1],
        ):
            with self.assertRaises(ValueError):
                gate.raw_worker_window(header + bad, 2)
        with self.assertRaises(ValueError):
            gate.raw_worker_window(header + window, 3)

    def test_callback_attribution_joins_largest_residual_by_index(self):
        clock = [SimpleNamespace(index=i, interval_ms=gap, outside_residual_ms=outside,
                                 prior_pump_ms=6, prior_present_ms=1, intended_wait_ms=0)
                 for i, gap, outside in [(0, 100, 4), (1, 80, 73)]]
        old = gate.largest_outside_interval("", clock)
        self.assertEqual(old["pump"], 1)
        self.assertNotIn("callbacks", old)
        log = ("[wall-callback] sequence: idx,before_last_present_dispatch_ns,slowest_callback\n"
               "[wall-callback-seq] 1,70000000,redraw\n"
               "[wall-callback-seq] 0,0,about_to_wait\n")
        result = gate.largest_outside_interval(log, clock)
        self.assertEqual(result["callbacks"], {"before_last_present_dispatch_ns": 70000000,
                                               "slowest_callback": "redraw"})
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            gate.largest_outside_interval(log + "[wall-callback-seq] 1,0,redraw\n", clock)

    def test_short_or_incomplete_session(self):
        self.rejects(fixture(pumps=350), "short window")
        self.rejects(self.text.replace("[wall-cadence-seq] 1,", "[truncated] 1,"), "incomplete host")
        self.rejects(self.text.replace("final reads=[1515", "final reads=[1200"), "before match")
        self.rejects(self.text + self.text, "not contiguous")
        self.rejects(self.text.replace("fn64-exit-diagnostic", "missing-exit"), "expected one")

    def test_long_window_cannot_pass_with_a_short_recording(self):
        self.rejects(self.text, "requested 7400 pumps", requested_pumps=7400)
        report = gate.check([self.save()], HASH, ("2x",), 58, 100, 10, 0, min_pumps=7400)
        self.assertFalse(report["passed"])
        self.assertIn("7400", " ".join(report["windows"][0]["errors"]))

    def test_audio_losses_are_located_even_after_the_last_heartbeat(self):
        log = self.text.replace("callbacks=50 underrun_sample_slots=96", "callbacks=50 underrun_sample_slots=0")
        log = log.replace("callbacks=80 underrun_sample_slots=96", "callbacks=80 underrun_sample_slots=192")
        report = self.grade(self.save(log))
        self.assertEqual(report["windows"][0]["audio_loss_windows"], [
            {"after_swap": 2085, "through_swap": 2145, "underrun_slots": 96, "dropped_slots": 0},
            {"after_swap": 2145, "through_swap": 2150, "underrun_slots": 96, "dropped_slots": 0},
        ])
        self.rejects(self.text.replace("phase=final swap=2150", "phase=final swap=2145"), "final guest swap")
        self.rejects(self.text.replace("callbacks=75 underrun_sample_slots=96", "callbacks=75 underrun_sample_slots=0"),
                     "audio loss counters moved backwards")

    def test_final_audio_covers_all_swapped_pumps_and_can_count_extra_swaps(self):
        log = self.text.replace("phase=final swap=2150", "phase=final swap=2152")
        log = log.replace("VI swap #2145", "VI swap #2151")
        result = self.grade(self.save(log))
        self.assertTrue(result["passed"], result)
        window, = result["windows"]
        self.assertEqual(window["audio_final"]["swap"], window["guest_swaps"] + 2)
        self.rejects(self.text.replace("phase=final swap=2150", "phase=final swap=2149"), "final guest swap")

    def test_match_heartbeat_read_wins_when_the_route_marker_arrives_early(self):
        marker = "[fn64-route] consumed port=0 read=1500 buttons=0x0000\n"
        early = "[fn64-geometry-playback] phase=heartbeat read=1270"
        delayed = self.text.replace(marker, "").replace(early, marker + early)
        result = self.grade(self.save(delayed))
        self.assertTrue(result["passed"], result)
        stamped = delayed.replace("; audio: samples=100", " read=1499; audio: samples=100")
        result = self.grade(self.save(stamped))
        self.assertTrue(result["passed"], result)
        self.rejects(stamped.replace("read=1499;", "read=1500;"), "no nonuniform heartbeat spanning")

    def test_intro_checks_visibility_motion_and_all_playback_budgets_without_the_schedule(self):
        route_argv = ["/WM.app/Contents/MacOS/Launch", "--render-scale", "2x"]
        log = fixture(pumps=5400, route="intro")

        def grade(text=log, argv=route_argv, **budgets):
            directory = self.save(text, argv=argv, requested_pumps=5400, finished_ns=100_000_000_001)
            return gate.check([directory], HASH, ("2x",), **{
                "min_hz": 62.5, "max_gap": 16, "max_empty": 1, "max_drop": 0,
                "route": "intro", **budgets,
            })

        with patch.object(gate, "ROUTE", self.out / "missing-schedule"):
            result = grade()
            self.assertTrue(result["passed"], result)
            self.assertEqual(result["budgets"]["min_pumps"], 5400)
            self.assertEqual(result["budgets"]["max_start_debt_ms"], 100)
            self.assertEqual(result["windows"][0]["visibility"]["native_intro_samples"], 3)
            self.assertIsNone(result["windows"][0]["controller_reads"])
            argv = ["playback", "check", str(self.out / "2x"), "--route", "intro", "--runtime-sha256", HASH,
                    "--scales", "2x", "--min-pump-hz", "62.5", "--max-pump-gap-ms", "16", "--max-underrun-ms", "1"]
            with patch.object(gate.sys, "argv", argv), redirect_stdout(StringIO()) as output:
                self.assertEqual(gate.main(), 0)
            self.assertEqual(json.loads(output.getvalue())["route"], "intro")
            for budgets, reason in (
                ({"min_hz": 63}, "host pump cadence"),
                ({"max_gap": 15}, "host pump cadence"),
                ({"max_empty": 0.99}, "audio loss"),
            ):
                with self.subTest(budgets=budgets):
                    self.assertIn(reason, " ".join(grade(**budgets)["windows"][0]["errors"]))
            frozen = re.sub(r"rgba_hash=[0-9a-f]{16}", "rgba_hash=" + "a" * 16, log)
            debt = fixture(pumps=5400, route="intro", start_debt=lambda i: 4 if i == 1 else 0)
            for text, reason, budgets in (
                (frozen, "uniform or frozen", {}),
                (log.replace("visible=1", "visible=0", 1), "reported hidden", {}),
                (log.replace("dropped_sample_slots=0 stream_hz", "dropped_sample_slots=1 stream_hz"), "audio loss", {}),
                (debt, "start debt 4.0 ms at pump 1 exceeds 3 ms", {"max_start_debt_ms": 3}),
            ):
                with self.subTest(reason=reason):
                    self.assertIn(reason, " ".join(grade(text, **budgets)["windows"][0]["errors"]))
            replay = grade(argv=[*route_argv, "--controller-replay=/route"])
            self.assertIn("includes a controller replay", " ".join(replay["windows"][0]["errors"]))

    def test_record_intro_defaults_to_5400_pumps_and_forwards_no_replay(self):
        app = self.out / "WM.app"
        launcher = app / "Contents/MacOS/Launch"
        launcher.parent.mkdir(parents=True)
        launcher.touch(mode=0o700)
        launcher.with_name("GameRuntime").write_bytes(b"content-free fixture")
        for pumps, flags in ((5400, []), (600, ["--pumps", "600"])):
            with self.subTest(pumps=pumps):
                out = self.out / f"intro-{pumps}"
                argv = ["playback", "record", "--app", str(app), "--out", str(out), "--scale", "2x",
                        "--route", "intro", *flags]
                with patch.object(gate.sys, "argv", argv), patch.object(
                    gate.subprocess, "run", return_value=SimpleNamespace(returncode=0)
                ) as launch, redirect_stdout(StringIO()):
                    self.assertEqual(gate.main(), 0)
                self.assertNotIn("--controller-replay", launch.call_args.args[0])
                self.assertEqual(launch.call_args.kwargs["env"]["FN64_PUMP_CENSUS_PUMPS"], str(pumps))
                receipt = json.loads((out / "window.json").read_text())
                self.assertEqual(
                    receipt["argv"],
                    [str(launcher.resolve()), "--render-scale", "2x", "--upscale-style", "crisp-hd"],
                )
                self.assertEqual(receipt["requested_pumps"], pumps)

    def test_local_matrix_records_one_binary_and_stops_on_failure(self):
        app = self.out / "WM.app"
        runtime = app / "Contents/MacOS/GameRuntime"
        runtime.parent.mkdir(parents=True)
        runtime.write_bytes(b"local candidate")
        calls = []
        def record(args):
            calls.append((args.scale, args.pumps))
            return 0
        def check(directories, expected_hash, scales, *budgets, max_start_debt_ms):
            self.assertEqual(expected_hash, gate.digest(runtime))
            self.assertEqual(max_start_debt_ms, 100)
            return {"passed": list(scales) != ["2x"], "windows": []}
        results = self.out / "matrix"
        with patch.object(gate, "record", side_effect=record), patch.object(gate, "check", side_effect=check), redirect_stdout(StringIO()):
            self.assertEqual(gate.verify(app, results), 1)
        self.assertEqual(calls, [("1x", 4300), ("2x", 4300)])
        self.assertFalse(json.loads((results / "verified.json").read_text())["passed"])
        calls.clear()
        results = self.out / "clean"
        with patch.object(gate, "record", side_effect=record), patch.object(gate, "check", return_value={"passed": True}), redirect_stdout(StringIO()):
            self.assertEqual(gate.verify(app, results), 0)
        self.assertEqual(calls, [("1x", 4300), ("2x", 4300), ("4x", 7400)])
        with self.assertRaises(FileExistsError):
            gate.verify(app, results)

    def test_accumulated_deadline_lateness_and_inclusive_boundary(self):
        # Successive 26 ms gaps against 16 ms deadlines build 110 ms of debt,
        # then 6 ms gaps clear it. The average and largest gap stay in budget.
        log = fixture(start_debt=lambda i: max(0, 11 - abs(i - 2390)) * 10)
        directory = self.save(log)
        for bound, passed in ((None, True), (111, True), (110, True), (100, False)):
            with self.subTest(bound=bound):
                result = gate.check([directory], HASH, ("2x",), 58, 100, 10, 0, max_start_debt_ms=bound)
                window, = result["windows"]
                self.assertEqual(result["budgets"]["max_start_debt_ms"], bound)
                self.assertEqual(window["host_max_start_debt_ms"], 110)
                self.assertEqual(window["host_max_start_debt_pump"], 2390)
                self.assertEqual(window["host_max_pump_gap_ms"], 26)
                longest = window["longest_host_interval"]
                self.assertEqual(longest["pump"], 2379)
                self.assertEqual(longest["interval_ms"], 26)
                self.assertEqual(longest["pump_ms"], 4)
                self.assertEqual(longest["present_ms"], 1)
                self.assertGreater(window["host_pump_hz"], 58)
                self.assertEqual(result["passed"], passed, result)
                if not passed:
                    self.assertIn("start debt 110.0 ms at pump 2390 exceeds 100 ms", window["errors"])

    def test_invalid_host_interval_component_rejects_capture(self):
        original = "[wall-cadence-seq] 1,16,16,16,0,0,0,4,1,11,0"
        self.assertIn(original, self.text)
        for index, bad in enumerate(("nan", "-1", "inf", "-0.1")):
            fields = original.split(",")
            fields[7 + index] = bad
            with self.subTest(index=index):
                self.rejects(self.text.replace(original, ",".join(fields)), "invalid interval component at pump 1")

    def test_one_invalid_start_debt_anywhere_fails_even_without_a_budget(self):
        before = "[wall-cadence-seq] 1,16,16,16,0,"
        for value in ("nan", "inf", "-0.01"):
            with self.subTest(value=value):
                self.rejects(self.text.replace(before, f"[wall-cadence-seq] 1,16,16,16,{value},"),
                             "invalid start debt at pump 1")

    def test_start_debt_budget_requires_a_positive_finite_value(self):
        for bound in (0, -1, float("inf"), float("nan")):
            with self.subTest(bound=bound), self.assertRaisesRegex(ValueError, "finite and positive"):
                gate.check([], HASH, ("2x",), 58, 100, 10, 0, max_start_debt_ms=bound)

    def test_match_route_requires_widescreen_camera(self):
        self.rejects(self.text.replace("camera profile: Widescreen", "camera profile: Original"), "widescreen")

    def test_slow_enhanced_frames_fail_even_when_every_heartbeat_advances(self):
        directory = self.save()
        def grade(rate):
            return gate.check([directory], HASH, ("2x",), 58, 100, 10, 0, min_enhanced_hz={"2x": rate})
        report = grade(3)
        self.assertTrue(report["passed"], report)
        self.assertAlmostEqual(report["windows"][0]["distinct_enhanced_hz"], 7 / 2.096)
        rejected = grade(4)
        self.assertFalse(rejected["passed"])
        self.assertIn("distinct enhanced fields per second", " ".join(rejected["windows"][0]["errors"]))

    def test_held_field_cannot_count_as_a_new_enhanced_selection(self):
        both = self.text.replace("submitted_2x=6", "submitted_2x=8").replace("distinct_2x=6", "distinct_2x=8")
        self.rejects(both, "distinct submissions exceed enhanced selections")
        # Previous unsubmitted selections cannot accumulate: the stage holds one field.
        local = self.text.replace("enhanced=2 ", "enhanced=9 ").replace("enhanced=6 ", "enhanced=10 ")
        self.rejects(local.replace("enhanced=9 native=20 held=3 submitted_2x=9", "enhanced=13 native=20 held=3 submitted_2x=9"),
                     "distinct submissions exceed new selections plus the staged field")

    def test_budget_audio_or_single_early_geometry_is_not_enough(self):
        self.rejects(self.text.replace("[fn64-audio-playback]", "[old-build]"), "exact final host audio")
        self.rejects(self.text.replace("callbacks=80 underrun_sample_slots=96", "callbacks=80 underrun_sample_slots=9600"),
                     "audio loss")
        self.rejects(self.text.replace("callbacks=80", "callbacks=10"), "disagree")
        earlier = next(r for r in self.text.splitlines() if r.startswith("[fn64-geometry-playback]"))
        self.rejects(self.text.replace(earlier, earlier + "\n" + earlier.replace("read=1270", "read=1380")),
                     "stalled between match heartbeats")
        self.rejects(self.text.replace("underrun_sample_slots=96", "underrun_sample_slots=4800"), "audio loss")
        self.rejects(self.text.replace("phase=heartbeat read=1510 eligible=200 enhanced=6",
                                      "phase=heartbeat read=1510 eligible=200 enhanced=2"), "stalled across")
        self.rejects(self.text.replace("GPU geometry at", "omitted"), "staged geometry extent")
        self.rejects(self.text.replace("callbacks=75", "callbacks=50"), "callbacks did not advance")
        self.rejects(self.text.replace("nonzero=75", "nonzero=0"), "signal evidence")
        self.rejects(self.text.replace("dropped_sample_slots=0", "dropped_sample_slots=2"), "audio loss")
        self.rejects(self.text.replace("0,0,0,16,0,0,0,4,1,11,0", "0,0,0,160,0,0,0,4,1,11,0"), "cadence")
        for label in ("enhanced", "submitted_2x"):
            self.rejects(self.text.replace(label+"=6", label+"=2").replace(label+"=9", label+"=2"),
                         "no newly selected")
        self.rejects(self.text.replace("submitted_4x=0", "submitted_4x=1"), "unexpected render density")
        self.rejects(self.text.replace("[fn64-geometry-playback]", "[no-density]"), "missing per-density")

    def test_counts_distinct_fields_that_reached_the_surface(self):
        first = hashlib.sha256(b"fixture-crop-1270").hexdigest()
        later = hashlib.sha256(b"fixture-crop-1510").hexdigest()
        for scale in ("2x", "4x"):
            text = fixture(scale)
            frozen = text.replace(f"distinct_{scale}=6", f"distinct_{scale}=2")
            for change, expected in [
                    (frozen, "distinct enhanced field submissions stalled"),
                    (text.replace(f"distinct_{scale}=6", f"distinct_{scale}=7"), "distinct fields exceed"),
                    (text.replace(f"distinct_{scale}=2", f"distinct_{scale}=1"),
                     "surface submissions in a heartbeat interval"),
                    (text.replace(f"distinct_{scale}=", "missing="), "missing per-density"),
                    (text.replace(later, first), "two different submitted crop hashes"),
                    (text.replace("stage_scale=" + scale[0] + " stage_sha256=" + later,
                                  "stage_scale=1 stage_sha256=" + later), "two different submitted crop hashes"),
                    (text.replace(later, "unmeasured"), "missing or invalid submitted crop"),
                    (text.replace(later, first).replace("stage_sha256=unmeasured", "stage_sha256=" + later),
                     "two different submitted crop hashes")]:
                with self.subTest(scale=scale, expected=expected):
                    r = self.grade(self.save(change, scale=scale), scales=(scale,))
                    self.assertFalse(r["passed"])
                    self.assertIn(expected, " ".join(r["windows"][0]["errors"]))
        self.rejects(self.text.replace("distinct_2x=6", "distinct_2x=2").replace(later, first),
                     "distinct enhanced field submissions stalled across match read 1500")
        r = self.grade(self.save(fixture("1x").replace(later, first), scale="1x"), scales=("1x",))
        self.assertFalse(r["passed"])

    def test_requires_native_match_visibility_at_every_density(self):
        for scale in gate.SCALES:
            text = fixture(scale)
            marker = "[fn64-geometry-playback] phase=final"
            for change, expected in [
                    ("visible=0 occlusion_epoch=2", "native window reported hidden"),
                    ("visible=1 occlusion_epoch=4", "visibility changed between match checkpoints"),
                    ("visible=1", "missing native visibility"),
                    ("occlusion_epoch=2", "missing native visibility")]:
                start, end = text.split(marker)
                end = end.replace("visible=1 occlusion_epoch=2", change, 1)
                with self.subTest(scale=scale, final=change):
                    result = self.grade(self.save(start + marker + end, scale=scale), scales=(scale,))
                    self.assertFalse(result["passed"])
                    self.assertIn(expected, " ".join(result["windows"][0]["errors"]))
        self.rejects(self.text.replace("visible=1 occlusion_epoch=2", "visible=0 occlusion_epoch=2", 1),
                     "native window reported hidden")
        self.rejects(self.text.replace("occlusion_epoch=2", "occlusion_epoch=0", 1),
                     "visibility changed between match checkpoints")
        self.rejects(self.text.replace("occlusion_epoch=2", "occlusion_epoch=unknown", 1), "missing native visibility")
        older = self.text.replace(" visible=1 occlusion_epoch=2", "")
        report = self.grade(self.save(older))["windows"][0]
        self.assertEqual(report["visibility"]["native_match_samples"], 0)
        self.assertIsNone(report["visibility"]["native_before_match_hidden"])

    def test_appkit_hidden_at_boot_and_after_teardown_are_outside_measured_match(self):
        marker = "[fn64-geometry-playback] phase=heartbeat read=1510"
        hidden = "[private-visibility] sec=0 visible=1 occlusion=8192\n"
        shown = "[private-window] shown=1 occlusion=8194\n"
        first = self.text.index("[fn64-geometry-playback]")
        early = self.text[self.text.index("[fn64-geometry-playback]"):].splitlines()[0]
        early = early.replace("read=1270", "read=120").replace("visible=1 occlusion_epoch=2",
                                                             "visible=0 occlusion_epoch=1")
        hb = next(s for s in self.text.splitlines() if s.startswith("[fn64-shell] present heartbeat:"))
        with_boot = self.text[:first] + early + "\n" + hb + "\n" + self.text[first:]
        result = self.grade(self.save(hidden + with_boot.replace(marker, shown + marker) + hidden))
        self.assertTrue(result["passed"], result)
        state = result["windows"][0]["visibility"]
        self.assertEqual(state["native_before_match_hidden"], 1)
        self.assertEqual(state["appkit"], {"before_match": {"samples": 1, "hidden": 1},
                                         "match": {"samples": 1, "hidden": 0}})
        for probe in [hidden, "[private-window] shown=0 occlusion=8194\n"]:
            self.rejects(self.text.replace(marker, probe + marker), "AppKit reported hidden")
        self.rejects(self.text.replace(marker, "[private-visibility] visible=1\n" + marker),
                     "incomplete AppKit visibility")
        self.rejects(self.text.replace("read=1270", "read=120"), "visibility does not span")

    def test_short_record_is_usable_for_diagnostics_and_refused_by_match_gate(self):
        app = self.out / "WM.app"
        bin_dir = app / "Contents/MacOS"
        bin_dir.mkdir(parents=True)
        (bin_dir / "Launch").touch(mode=0o700)
        runtime = bin_dir / "GameRuntime"
        runtime.write_bytes(b"content-free fixture")
        out = self.out / "short"
        args = SimpleNamespace(app=app, out=out, pumps=600, scale="4x", timeout=10)
        with patch.object(gate.subprocess, "run", return_value=SimpleNamespace(returncode=0)) as launch, redirect_stdout(StringIO()):
            self.assertEqual(gate.record(args), 0)
        self.assertEqual(launch.call_args.kwargs["env"]["FN64_PUMP_CENSUS_PUMPS"], "600")
        self.assertEqual(json.loads((out / "window.json").read_text())["requested_pumps"], 600)
        result = gate.check([out], gate.digest(runtime), ["4x"], 58, 100, 0, 0)
        self.assertFalse(result["passed"])
        self.assertIn("shorter than the match gate", " ".join(result["windows"][0]["errors"]))

    def test_record_observes_compilers_during_the_window_and_preserves_grade(self):
        app = self.out / "WM.app"
        bin_dir = app / "Contents/MacOS"
        bin_dir.mkdir(parents=True)
        (bin_dir / "Launch").touch(mode=0o700)
        runtime = bin_dir / "GameRuntime"
        runtime.write_bytes(b"fixture")
        out = self.out / "observed"
        game = MagicMock()
        game.__enter__.return_value = game
        game.poll.return_value = None
        tick = gate.subprocess.TimeoutExpired("game", 1)
        game.wait.side_effect = [tick, tick, tick, 0]
        def launch(command, **kwargs):
            self.assertEqual(command[0], "/usr/bin/sandbox-exec")
            kwargs["stdout"].write(self.text.replace("/WM.app/", f"{app.resolve()}/").encode())
            return game
        samples = [
            SimpleNamespace(stdout="/bin/launchd\n/Apps/rustc helper\n"),
            SimpleNamespace(stdout="/Rust Tools/cargo\n/other/cargo\n/private/rustc\n/p/clippy-driver-old\n"),
            gate.subprocess.TimeoutExpired("ps", 0.5),
            SimpleNamespace(stdout="/Rust Tools/clippy-driver\n/usr/bin/xcodebuild\n"),
        ]
        argv = ["playback", "record", "--app", str(app), "--out", str(out), "--scale", "2x",
                "--observe-build-contention"]
        with patch.object(gate.sys, "argv", argv), patch.object(gate.subprocess, "Popen", side_effect=launch), \
             patch.object(gate.subprocess, "run", side_effect=samples) as ps, \
             patch.object(gate.time, "time_ns", side_effect=[1, 80_000_000_001]), redirect_stdout(StringIO()):
            self.assertEqual(gate.main(), 0)
        self.assertEqual(ps.call_count, 4)
        for call in ps.call_args_list:
            self.assertEqual(call.args[0], ["ps", "-Ao", "comm="])
            self.assertLessEqual(call.kwargs["timeout"], 1)
        expected = {"successful_samples": 3, "sample_errors": 1, "samples_with_builds": 2,
                    "samples_by_basename": {"cargo": 1, "rustc": 1, "clippy-driver": 1, "xcodebuild": 1}}
        timeline = json.loads((out / "window.json").read_text())["build_contention"]["timeline"]
        self.assertEqual([s["tools"] for s in timeline], [[], ["cargo", "rustc"], None, ["clippy-driver", "xcodebuild"]])
        elapsed = [s["elapsed_ms"] for s in timeline]
        self.assertEqual(elapsed, sorted(elapsed))
        expected["timeline"] = timeline
        self.assertEqual(json.loads((out / "window.json").read_text())["build_contention"], expected)
        report = gate.check([out], gate.digest(runtime), ["2x"], 58, 100, 10, 0)
        self.assertTrue(report["passed"], report)
        self.assertEqual(report["windows"][0]["build_contention"], expected)

    def test_unavailable_build_samples_preserve_record_timeout(self):
        app = self.out / "WM.app"
        bin_dir = app / "Contents/MacOS"
        bin_dir.mkdir(parents=True)
        (bin_dir / "Launch").touch(mode=0o700)
        (bin_dir / "GameRuntime").write_bytes(b"fixture")
        out = self.out / "timed-out"
        args = SimpleNamespace(app=app, out=out, pumps=4300, scale="2x", timeout=1,
                               observe_build_contention=True)
        with patch.object(gate.subprocess, "Popen") as launch, \
             patch.object(gate.subprocess, "run", side_effect=OSError("private details")) as ps, \
             patch.object(gate.time, "monotonic", side_effect=[0, 0, 0.2, 1]), redirect_stdout(StringIO()):
            game = launch.return_value.__enter__.return_value
            game.poll.return_value = None
            game.wait.side_effect = gate.subprocess.TimeoutExpired("game", 0.8)
            self.assertEqual(gate.record(args), 124)
            game.kill.assert_called_once()
            ps.assert_called_once()
        receipt = json.loads((out / "window.json").read_text())
        self.assertEqual(receipt["exit_code"], 124)
        self.assertEqual(receipt["build_contention"], {
            "timeline": [{"elapsed_ms": 0, "tools": None}],
            "successful_samples": 0, "sample_errors": 1, "samples_with_builds": 0,
            "samples_by_basename": {"cargo": 0, "rustc": 0, "clippy-driver": 0, "xcodebuild": 0},
        })

    def test_underrun_seq_joins_census_pumps_and_closes_final_totals(self):
        rows = ("[audio-underrun-seq] sequence=1 callback_since_origin_ns=-5000000 reason=ring_empty "
                "requested_sample_slots=48 delivered_sample_slots=0 missing_sample_slots=48 "
                "ring_sample_slots_before=0 phase=waiting\n"
                "[audio-underrun-seq] sequence=2 callback_since_origin_ns=33000000 reason=ring_short "
                "requested_sample_slots=48 delivered_sample_slots=0 missing_sample_slots=48 "
                "ring_sample_slots_before=unknown phase=guest_step\n")
        window = ("[audio-underrun-window] schema=fn64.audio-underrun-seq.v1 origin=pump_census_wall_origin "
                  "rows=2 missing_sample_slots=96 final_cut_since_origin_ns=70000000000 rows_through_final_cut=2 "
                  "missing_sample_slots_through_final_cut={cut} telemetry_lost={lost} lossy_drains={drains} "
                  "retention_overflow=0\n")
        modes = {"diagnostic_modes": {"FN64_AUDIO_UNDERRUN_SEQ": "1", "FN64_PRESENTATION_TRACE": None}}
        report = self.grade(self.save(self.text + rows + window.format(cut=96, lost=0, drains=0), **modes))["windows"][0]
        self.assertEqual(report["errors"], [])
        seq = report["audio_underrun_seq"]
        self.assertEqual([r["pump"] for r in seq["rows"]], [None, 2])
        self.assertEqual((seq["by_reason"], seq["by_phase"], seq["before_census_rows"]),
                         ({"ring_empty": 1, "ring_short": 1}, {"guest_step": 1, "waiting": 1}, 1))
        self.assertTrue(seq["final_accounting"]["closed"])
        for timestamp, location in [(39000000, "between_pumps"), (90000000000, "after_last_measured_interval")]:
            shifted = rows.replace("33000000", str(timestamp))
            result = self.grade(self.save(self.text + shifted + window.format(cut=96, lost=0, drains=0),
                                          **modes))["windows"][0]["audio_underrun_seq"]
            self.assertEqual(result["rows"][1]["callback_location"], location)
            self.assertIsNone(result["rows"][1]["pump"])
            self.assertEqual(result["before_census_rows"], 1)
        lossy = self.grade(self.save(self.text + rows + window.format(cut=96, lost=3, drains=1), scale="2x", **modes))
        self.assertFalse(lossy["windows"][0]["audio_underrun_seq"]["final_accounting"]["closed"])
        bad = self.grade(self.save(self.text + rows + window.format(cut=96, lost=0, drains=0).replace("rows=2", "rows=3"),
                                   **modes))
        self.assertIn("underrun rows disagree with their window totals", bad["windows"][0]["errors"])
        missing = self.grade(self.save(self.text, **modes))
        self.assertIn("FN64_AUDIO_UNDERRUN_SEQ requested but found 0 complete underrun windows",
                      missing["windows"][0]["errors"])
        self.assertIsNone(self.grade(self.save(self.text))["windows"][0]["audio_underrun_seq"])

    def test_record_preserves_hook_and_hashes_the_runtime(self):
        app = self.out / "WM.app"
        bin_dir = app / "Contents/MacOS"
        bin_dir.mkdir(parents=True)
        (bin_dir / "Launch").touch(mode=0o700)
        (bin_dir / "GameRuntime").write_bytes(b"content-free fixture")
        out = self.out / "capture"
        def fake_run(cmd, **kwargs):
            self.assertIn("DYLD_INSERT_LIBRARIES=/private/monitor.dylib", cmd)
            self.assertEqual(kwargs["env"]["FN64_PRESENT_CACHE"], "suppress")
            self.assertEqual(kwargs["env"]["FN64_RAW_DPC_SLOW_BATCH_SKIP_MS"], "42500")
            self.assertEqual(kwargs["env"]["FN64_STUDY_RAW_CUTOFF"], "8192")
            self.assertEqual(kwargs["env"]["FN64_PUMP_CENSUS_SEQUENCE"], "4300")
            self.assertIn("deny file-write*", " ".join(cmd))
            self.assertEqual(cmd[cmd.index("--camera") + 1], "widescreen")
            kwargs["stdout"].write(b"output")
            return SimpleNamespace(returncode=0)
        with patch.dict("os.environ", {"DYLD_INSERT_LIBRARIES": "/private/monitor.dylib", "FN64_PRESENT_CACHE": "suppress",
                                      "FN64_STUDY_RAW_CUTOFF": "8192",
                                      "RAYON_NUM_THREADS": "4", "FN64_PARALLEL_RASTER": "0", "FN64_EXPERIMENT_EARLY_DMA_IDLE": "1",
                                      "FN64_RAW_DPC_SLOW_BATCH_US": "25000", "FN64_RAW_DPC_SLOW_BATCH_SKIP_MS": "42500"}, clear=True), \
             patch.object(gate.subprocess, "run", side_effect=fake_run), redirect_stdout(StringIO()):
            self.assertEqual(gate.record(SimpleNamespace(app=app, out=out, pumps=4300, scale="1x", timeout=10)), 0)
        receipt = json.loads((out / "window.json").read_text())
        self.assertNotIn("build_contention", receipt)
        self.assertEqual(receipt["requested_raster_cutoff_pixels"], "8192")
        self.assertEqual(receipt["worker_settings"], {"RAYON_NUM_THREADS": "4", "FN64_PARALLEL_RASTER": "0",
                                                      "FN64_PHASE_TIMING": None, "FN64_FRAME_CENSUS": None, "FN64_EXPERIMENT_EARLY_DMA_IDLE": "1",
                                                      "FN64_RAW_DPC_SLOW_BATCH_US": "25000", "FN64_RAW_DPC_SLOW_BATCH_SKIP_MS": "42500"})
        self.assertEqual(receipt["diagnostic_modes"], {"FN64_AUDIO_UNDERRUN_SEQ": None, "FN64_PRESENTATION_TRACE": None})
        self.assertEqual(receipt["runtime_sha256"], gate.digest(bin_dir / "GameRuntime"))
        self.assertEqual(receipt["runtime_log_sha256"], hashlib.sha256(b"output").hexdigest())
        self.assertLess(receipt["started_ns"], receipt["finished_ns"])


if __name__ == "__main__":
    unittest.main()
