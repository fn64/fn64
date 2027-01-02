#!/usr/bin/env python3
"""Comprehensive planted-regression and edge-case tests for scripts/nightly-20-card.py."""
from __future__ import annotations

import contextlib
from datetime import datetime, timedelta, timezone
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = Path(__file__).with_name("nightly-20-card.py")
CAP_SCRIPT = Path(__file__).with_name("check-app-play.py")


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


N20 = load_module("fn64_nightly_20_card_test_mod", SCRIPT)
CAP = N20.CAP


class Nightly20CardTests(unittest.TestCase):
    PANEL_SIZE = 20

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="fn64-nightly-20-test-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.state_dir = self.root / "state"
        self.reports_dir = self.root / "reports"
        self.reports_dir.mkdir()
        self.engine_sha = "a" * 40
        self.now = datetime(2027, 1, 2, 6, 0, 0, tzinfo=timezone.utc)

        # Build a 20-game synthetic panel with zero commercial assets or literal ROM hashes.
        self.scene_entries = []
        self.scene_meta: dict[str, tuple[str, str]] = {}
        script_path = self.root / "play.json"
        script_path.write_text(json.dumps([[0, 0, 0]] * 300), encoding="utf-8")
        script_sha = CAP.compute_file_sha256(script_path)

        for idx in range(1, self.PANEL_SIZE + 1):
            sid = f"panel_game_{idx:02d}"
            rom_path = self.root / f"{sid}.bin"
            rom_path.write_bytes(b"\x80\x37\x12\x40" + f"fixture-{idx:02d}".encode().ljust(60, b"\x00"))
            rom_sha = CAP.compute_normalized_rom_sha256(rom_path)
            self.scene_meta[sid] = (rom_sha, script_sha)
            self.scene_entries.append({
                "id": sid,
                "rom": rom_path.name,
                "play_script": script_path.name,
                "fields": 300,
                "play_window_start": 60,
                "pin_fields": [60, 180],
                "scale": 4,
                "widescreen": "16:9",
                "expected_gpu_backend": "metal",
            })

        self.scenes_path = self.root / "panel-20.json"
        self.scenes_path.write_text(
            json.dumps({"schema": CAP.SCENES_SCHEMA_V1, "scenes": self.scene_entries}, indent=2),
            encoding="utf-8",
        )
        self.scenes = CAP.load_scenes(self.scenes_path)
        self.baseline_path = self.state_dir / "baseline.json"
        self.thresholds = N20.AlertThresholds()

    def make_report(self, sid: str, *, engine_mode: str = CAP.DEFAULT_ENGINE_MODE, **overrides) -> dict:
        rom_sha, script_sha = self.scene_meta[sid]
        rep = CAP._synthetic_report(
            rom_sha256=rom_sha,
            script_sha256=script_sha,
            engine_sha=self.engine_sha,
            engine_mode=engine_mode,
        )
        rep.update(overrides)
        return rep

    def write_clean_reports(self, *, overrides_by_scene: dict[str, dict] | None = None, omit: set[str] | None = None, mtime: datetime | None = None) -> Path:
        out = Path(tempfile.mkdtemp(prefix="reps-", dir=self.root))
        overrides_by_scene = overrides_by_scene or {}
        omit = omit or set()
        ts = (mtime or self.now).timestamp()
        for entry in self.scene_entries:
            sid = entry["id"]
            if sid in omit:
                continue
            rep = self.make_report(sid, **overrides_by_scene.get(sid, {}))
            p = out / f"{sid}.report.json"
            p.write_text(json.dumps(rep), encoding="utf-8")
            os.utime(p, (ts, ts))
        return out

    def write_summary(self, *, generated_at: datetime | None = None, overrides_by_scene: dict[str, dict] | None = None, omit: set[str] | None = None, status: str = "pass", raw_scene_entries: list | None = None) -> Path:
        overrides_by_scene = overrides_by_scene or {}
        omit = omit or set()
        scenes_list = raw_scene_entries if raw_scene_entries is not None else [
            {
                "id": entry["id"],
                "status": "pass",
                "elapsed_secs": 1.2,
                "report": self.make_report(entry["id"], **overrides_by_scene.get(entry["id"], {})),
                "failures": [],
            }
            for entry in self.scene_entries
            if entry["id"] not in omit
        ]
        payload = {
            "schema": CAP.SUMMARY_SCHEMA_V1,
            "status": status,
            "generated_at": N20.format_utc(generated_at or self.now),
            "host_check": "loadavg1=1.20 cpus=16 ratio=0.08",
            "platform": "darwin",
            "expected_engine_sha": self.engine_sha,
            "scenes": scenes_list,
            "failures": [],
        }
        p = Path(tempfile.mkdtemp(prefix="sum-", dir=self.root)) / "summary.json"
        p.write_text(json.dumps(payload), encoding="utf-8")
        return p

    def bootstrap_baseline(self) -> dict:
        summary = self.write_summary()
        rc, res = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=summary,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            write_baseline_mode=True,
            run_id="2027-01-01-baseline",
            now_dt=self.now,
        )
        self.assertEqual(rc, 0, res["alerts"])
        self.assertTrue(self.baseline_path.is_file())
        return res

    def test_clean_20_game_run_records_append_only_history_and_passes(self):
        self.bootstrap_baseline()
        # Idle audio silence with 0 active underruns MUST still pass cleanly.
        summary = self.write_summary(
            overrides_by_scene={
                "panel_game_03": {
                    "audio_idle_silence_ms": 240.0,
                    "audio_underrun_slots": 48,
                    "audio_idle_underrun_slots": 48,
                    "audio_active_underrun_slots": 0,
                }
            }
        )
        rc, res = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=summary,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="2027-01-02-clean",
            now_dt=self.now,
        )
        self.assertEqual(rc, 0, res["alerts"])
        self.assertEqual(res["status"], "pass")
        self.assertEqual(res["panel_scenes_present"], 20)
        self.assertEqual(res["alert_count"], 0)
        history = [json.loads(line) for line in (self.state_dir / "history.jsonl").read_text().splitlines() if line.strip()]
        self.assertEqual(len(history), 2)
        latest = history[-1]
        self.assertEqual(len(latest["games"]), 20)
        g1 = latest["games"]["panel_game_01"]
        for field in (
            "play_ok",
            "play_native_share",
            "non_idle_native_share",
            "hd_pct",
            "ws_pct",
            "audio_active_underrun_slots",
            "emulation_ms_p50",
            "emulation_ms_p95",
        ):
            self.assertIn(field, g1)
        md = N20.format_summary_markdown(res)
        self.assertIn("Nightly 20-Game Card: PASS", md)
        self.assertIn("panel_game_20", md)

    def test_planted_regression_in_every_metric_triggers_alert_and_nonzero_exit(self):
        self.bootstrap_baseline()
        cases = [
            ("play_crash_outcome", {"outcome": "crashed"}, "play_failure"),
            ("play_window_occluded", {"window_visible_all_seconds": False, "occluded_fields": 4}, "disturbed_host"),
            ("play_window_unfocused", {"unfocused_fields": 2, "focus_loss_transitions": 1}, "disturbed_host"),
            ("play_1x_pin_mismatch", {"pin_hashes": {"60": "0000222233334444", "180": "5555666677778888"}}, "pin_hash_mismatch"),
            ("play_4x_hd_pin_mismatch", {"hd_pin_hashes": {"60": "ffff222233334444", "180": "bbbb666677778888"}}, "hd_pin_hash_mismatch"),
            ("dynamic_receives_native_mode", {
                "engine_mode": "native",
                "execution_lane": "native-overlays",
                "native_instructions": 912_000,
                "play_native_instructions": 760_000,
                "dynamic_instructions": 38_000,
                "play_native_share": round(760_000 / 790_000, 6),
                "non_idle_native_share": round(912_000 / 950_000, 6),
            }, "cpu_lane_mismatch"),
            ("dynamic_nonzero_native_instructions", {
                "native_instructions": 1_000,
                "play_native_instructions": 500,
                "dynamic_instructions": 949_000,
                "play_native_share": round(500 / 790_000, 6),
                "non_idle_native_share": round(1_000 / 950_000, 6),
                "native_by_origin": {"proven_resident": 1_000},
            }, "cpu_lane_mismatch"),
            ("dynamic_contradictory_native_by_origin", {
                "native_instructions": 0,
                "play_native_instructions": 0,
                "native_by_origin": {"proven_resident": 1_000},
            }, "cpu_lane_mismatch"),
            ("hd_pct_drop", {"hd_fields": 280}, "hd_pct_drop"),
            ("hd_sd_switches_increase", {"hd_sd_switches": 3}, "hd_sd_switches_increase"),
            ("new_refusal_reason", {"refusal_reasons": {"depth_alias": 2}}, "new_refusal_reason"),
            ("ws_pct_drop", {"ws_fields": 270}, "ws_pct_drop"),
            ("active_audio_underrun", {
                "audio_underrun_slots": 2,
                "audio_active_underrun_slots": 2,
                "audio_idle_underrun_slots": 0,
            }, "active_audio_underrun"),
            ("audio_disabled", {"audio_enabled": False}, "audio_failure"),
            ("audio_zero_callbacks", {"audio_callbacks": 0}, "audio_failure"),
            ("audio_observation_drops", {"audio_observation_drops": 1}, "audio_failure"),
            ("emulation_ms_p50_regression", {
                "emulation_ms": {"p50": 4.60, "p95": 5.5, "max": 7.0, "mean": 4.7},
            }, "emulation_ms_p50_regression"),
            ("emulation_ms_p95_regression", {
                "emulation_ms": {"p50": 4.0, "p95": 6.40, "max": 7.5, "mean": 4.5},
            }, "emulation_ms_p95_regression"),
            ("emulation_cpu_ms_p50_regression", {
                "emulation_cpu_ms": {"p50": 4.10, "p95": 4.8, "max": 6.0, "mean": 4.2},
            }, "emulation_cpu_ms_p50_regression"),
            ("emulation_cpu_ms_p95_regression", {
                "emulation_cpu_ms": {"p50": 3.5, "p95": 5.60, "max": 6.5, "mean": 4.0},
            }, "emulation_cpu_ms_p95_regression"),
        ]
        for label, mutation, expected_kind in cases:
            with self.subTest(case=label):
                summary = self.write_summary(overrides_by_scene={"panel_game_07": mutation})
                rc, res = N20.evaluate_panel(
                    scenes=self.scenes,
                    state_dir=self.state_dir,
                    baseline_path=self.baseline_path,
                    thresholds=self.thresholds,
                    summary_path=summary,
                    expected_count=self.PANEL_SIZE,
                    expected_engine_sha=self.engine_sha,
                    run_id=f"planted-{label}",
                    now_dt=self.now,
                )
                self.assertEqual(rc, 1, f"{label} unexpectedly passed")
                kinds = {a["kind"] for a in res["alerts"] if a["scene_id"] == "panel_game_07"}
                self.assertIn(expected_kind, kinds, f"{label}: got kinds {kinds}, alerts={res['alerts']}")

    def test_stale_missing_incomplete_corrupt_and_missing_baseline_fail_loudly(self):
        # 1. Missing baseline MUST alert (never silently pass).
        summary_ok = self.write_summary()
        rc_nobase, res_nobase = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=summary_ok,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="no-baseline",
            now_dt=self.now,
        )
        self.assertEqual(rc_nobase, 1)
        self.assertIn("missing_baseline", {a["kind"] for a in res_nobase["alerts"]})

        self.bootstrap_baseline()

        # 2. Stale run (> 36h old) MUST trigger stale_run alert.
        stale_summary = self.write_summary(generated_at=self.now - timedelta(hours=40))
        rc_stale, res_stale = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=stale_summary,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="stale-run",
            now_dt=self.now,
        )
        self.assertEqual(rc_stale, 1)
        self.assertIn("stale_run", {a["kind"] for a in res_stale["alerts"]})

        # 3. Missing 1 of 20 scenes MUST trigger missing_report alert.
        missing_summary = self.write_summary(omit={"panel_game_19"})
        rc_miss, res_miss = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=missing_summary,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="missing-19",
            now_dt=self.now,
        )
        self.assertEqual(rc_miss, 1)
        self.assertTrue(
            any(a["scene_id"] == "panel_game_19" and a["kind"] == "missing_report" for a in res_miss["alerts"]),
            res_miss["alerts"],
        )

        # 4. Incomplete panel (e.g. manifest has 19 games while expected_count=20) MUST alert.
        rc_inc, res_inc = N20.evaluate_panel(
            scenes=self.scenes[:-1],
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=self.write_summary(omit={"panel_game_20"}),
            expected_count=20,
            expected_engine_sha=self.engine_sha,
            run_id="incomplete-panel",
            now_dt=self.now,
        )
        self.assertEqual(rc_inc, 1)
        self.assertIn("incomplete_panel", {a["kind"] for a in res_inc["alerts"]})

        # 5. Corrupt JSON / duplicate keys / NaN report in reports_dir MUST alert.
        rep_dir = self.write_clean_reports()
        (rep_dir / "panel_game_04.report.json").write_text("{corrupt json", encoding="utf-8")
        dup_raw = (rep_dir / "panel_game_05.report.json").read_text(encoding="utf-8")
        (rep_dir / "panel_game_05.report.json").write_text(
            dup_raw.replace("{", '{"engine_sha": null, ', 1), encoding="utf-8"
        )
        nan_raw = (rep_dir / "panel_game_06.report.json").read_text(encoding="utf-8")
        (rep_dir / "panel_game_06.report.json").write_text(
            nan_raw.replace('"audio_idle_silence_ms": 20.0', '"audio_idle_silence_ms": NaN'),
            encoding="utf-8",
        )
        rc_corrupt, res_corrupt = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            reports_dir=rep_dir,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="corrupt-reports",
            now_dt=self.now,
        )
        self.assertEqual(rc_corrupt, 1)
        corrupt_scenes = {a["scene_id"] for a in res_corrupt["alerts"] if a["kind"] == "corrupt_report"}
        self.assertEqual(corrupt_scenes, {"panel_game_04", "panel_game_05", "panel_game_06"})

        # 6. Disturbed host summary MUST alert.
        disturbed_summary = self.write_summary(status="disturbed_host", raw_scene_entries=[])
        rc_dist, res_dist = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=disturbed_summary,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="disturbed-host",
            now_dt=self.now,
        )
        self.assertEqual(rc_dist, 1)
        self.assertIn("disturbed_host", {a["kind"] for a in res_dist["alerts"]})

    def test_replaying_same_failing_run_deduplicates_alerts_jsonl(self):
        self.bootstrap_baseline()
        # Plant 5 distinct regressions across 5 games (mirrors Opus PR 3 replay requirement).
        summary = self.write_summary(
            overrides_by_scene={
                "panel_game_01": {"hd_fields": 260},
                "panel_game_02": {"ws_fields": 260},
                "panel_game_03": {"audio_underrun_slots": 1, "audio_active_underrun_slots": 1},
                "panel_game_04": {"emulation_ms": {"p50": 4.0, "p95": 7.0, "max": 8.0, "mean": 4.5}},
                "panel_game_05": {
                    "hd_sd_switches": 4,
                },
            }
        )
        rc1, res1 = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=summary,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="replay-2027-01-01",
            now_dt=self.now,
        )
        rc2, res2 = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=summary,
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="replay-2027-01-01",
            now_dt=self.now,
        )
        self.assertEqual(rc1, 1)
        self.assertEqual(rc2, 1)
        self.assertEqual(res1["alert_count"], 5)
        self.assertEqual(res1["emitted_new_alerts"], 5)
        self.assertEqual(res2["alert_count"], 5)
        self.assertEqual(res2["emitted_new_alerts"], 0)
        persisted = [json.loads(line) for line in (self.state_dir / "alerts.jsonl").read_text().splitlines() if line.strip()]
        self.assertEqual(len(persisted), 5)

    def test_check_freshness_catches_missing_stale_and_failed_history(self):
        # Missing history alerts loudly.
        empty_state = self.root / "empty-state"
        rc_empty, res_empty = N20.check_freshness(state_dir=empty_state, expected_count=20, now_dt=self.now)
        self.assertEqual(rc_empty, 1)
        self.assertIn("missing_report", {a["kind"] for a in res_empty["alerts"]})

        # Fresh passing baseline run passes check_freshness.
        self.bootstrap_baseline()
        rc_ok, res_ok = N20.check_freshness(state_dir=self.state_dir, max_age_hours=36.0, expected_count=20, now_dt=self.now + timedelta(hours=12))
        self.assertEqual(rc_ok, 0, res_ok["alerts"])

        # Same run 40 hours later fails check_freshness with stale_run.
        rc_stale, res_stale = N20.check_freshness(state_dir=self.state_dir, max_age_hours=36.0, expected_count=20, now_dt=self.now + timedelta(hours=40))
        self.assertEqual(rc_stale, 1)
        self.assertIn("stale_run", {a["kind"] for a in res_stale["alerts"]})

    def test_cli_end_to_end_live_mock_app_and_alert_out(self):
        # Build a 2-scene manifest and a cross-platform mock release binary to test CLI `--bin`.
        two_scenes = self.root / "panel-2.json"
        two_scenes.write_text(
            json.dumps({"schema": CAP.SCENES_SCHEMA_V1, "scenes": self.scene_entries[:2]}),
            encoding="utf-8",
        )
        payload_dir = self.root / "mock-payloads"
        payload_dir.mkdir()
        for entry in self.scene_entries[:2]:
            sid = entry["id"]
            (payload_dir / f"{sid}.json").write_text(json.dumps(self.make_report(sid)), encoding="utf-8")
        mock_bin = self.root / "mock_fn64.py"
        mock_bin.write_text(
            f"#!{sys.executable}\n"
            "import json, sys\n"
            "from pathlib import Path\n"
            "args = sys.argv[1:]\n"
            "rep = Path(args[args.index('--play-report') + 1])\n"
            "sid = rep.name.removesuffix('.report.json')\n"
            f"src = Path({str(payload_dir)!r}) / f'{{sid}}.json'\n"
            "rep.parent.mkdir(parents=True, exist_ok=True)\n"
            "rep.write_text(src.read_text(encoding='utf-8'), encoding='utf-8')\n",
            encoding="utf-8",
        )
        mock_bin.chmod(0o700)

        live_state = self.root / "live-state"
        alert_json = self.root / "alert-out.json"
        with (patch.object(CAP, "check_host_quiet", return_value=(True, "quiet")),
              contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO())):
            rc_base = N20.main([
                "--scenes", str(two_scenes),
                "--bin", str(mock_bin),
                "--state-dir", str(live_state),
                "--write-baseline",
                "--expected-count", "2",
                "--expected-engine-sha", self.engine_sha,
                "--run-id", "live-base",
            ])
        self.assertEqual(rc_base, 0)

        # Plant an active audio underrun in scene 2 and verify CLI exits 1 + writes structured alert JSON.
        bad = self.make_report("panel_game_02", audio_underrun_slots=3, audio_active_underrun_slots=3)
        (payload_dir / "panel_game_02.json").write_text(json.dumps(bad), encoding="utf-8")
        with (patch.object(CAP, "check_host_quiet", return_value=(True, "quiet")),
              contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err):
            rc_bad = N20.main([
                "--scenes", str(two_scenes),
                "--bin", str(mock_bin),
                "--state-dir", str(live_state),
                "--expected-count", "2",
                "--expected-engine-sha", self.engine_sha,
                "--run-id", "live-bad",
                "--alert-out", str(alert_json),
                "--format", "json",
            ])
        self.assertEqual(rc_bad, 1)
        alert_doc = json.loads(alert_json.read_text(encoding="utf-8"))
        self.assertEqual(alert_doc["schema"], N20.ALERT_SCHEMA_V1)
        self.assertEqual(alert_doc["status"], "alert")
        self.assertIn("active_audio_underrun", {a["kind"] for a in alert_doc["alerts"]})
        self.assertIn("NIGHTLY-20 ALERT", err.getvalue())
        self.assertEqual(json.loads(out.getvalue())["alert_count"], alert_doc["alert_count"])

    def test_b1_crashed_app_and_failed_summary_status_alert_and_block_baseline(self):
        # 1. Mock `--bin` exiting 1 or SIGABRT (-6) AFTER writing a valid report JSON MUST
        # fail loudly (rc=1), report play_failure carrying the exit status, exclude the crashed
        # scene from panel_scenes_present, and refuse `--write-baseline`.
        two_scenes = self.root / "panel-2-crash.json"
        two_scenes.write_text(
            json.dumps({"schema": CAP.SCENES_SCHEMA_V1, "scenes": self.scene_entries[:2]}),
            encoding="utf-8",
        )
        payload_dir = self.root / "crash-payloads"
        payload_dir.mkdir()
        for entry in self.scene_entries[:2]:
            sid = entry["id"]
            (payload_dir / f"{sid}.json").write_text(json.dumps(self.make_report(sid)), encoding="utf-8")

        for label, crash_code in (("exit_1", "sys.exit(1)"), ("sigabrt", "os.kill(os.getpid(), signal.SIGABRT)")):
            with self.subTest(crash=label):
                mock_bin = self.root / f"mock_crash_{label}.py"
                mock_bin.write_text(
                    f"#!{sys.executable}\n"
                    "import os, signal, sys\n"
                    "from pathlib import Path\n"
                    "args = sys.argv[1:]\n"
                    "rep = Path(args[args.index('--play-report') + 1])\n"
                    "sid = rep.name.removesuffix('.report.json')\n"
                    f"src = Path({str(payload_dir)!r}) / f'{{sid}}.json'\n"
                    "rep.parent.mkdir(parents=True, exist_ok=True)\n"
                    "rep.write_text(src.read_text(encoding='utf-8'), encoding='utf-8')\n"
                    "if sid == 'panel_game_02':\n"
                    f"    {crash_code}\n",
                    encoding="utf-8",
                )
                mock_bin.chmod(0o700)
                crash_state = self.root / f"crash-state-{label}"
                with (patch.object(CAP, "check_host_quiet", return_value=(True, "quiet")),
                      contextlib.redirect_stdout(io.StringIO()) as out,
                      contextlib.redirect_stderr(io.StringIO())):
                    rc = N20.main([
                        "--scenes", str(two_scenes),
                        "--bin", str(mock_bin),
                        "--state-dir", str(crash_state),
                        "--write-baseline",
                        "--expected-count", "2",
                        "--expected-engine-sha", self.engine_sha,
                        "--run-id", f"crash-{label}",
                        "--format", "json",
                    ])
                self.assertEqual(rc, 1)
                self.assertFalse((crash_state / "baseline.json").exists(), "crashed run must not write baseline")
                doc = json.loads(out.getvalue())
                self.assertEqual(doc["panel_scenes_present"], 1)
                self.assertFalse(doc["games"]["panel_game_02"]["play_ok"])
                p2_alerts = [a for a in doc["alerts"] if a["scene_id"] == "panel_game_02"]
                self.assertTrue(
                    any(a["kind"] == "play_failure" and "exited with status" in a["summary"] for a in p2_alerts),
                    doc["alerts"],
                )

        # 2. Saved summary with failed, missing, or garbage top-level status OR per-scene
        # status != 'pass' (even when every scene attached a valid report!) MUST fail loudly
        # and refuse `--write-baseline`.
        self.bootstrap_baseline()
        for bad_status in ("fail", None, "", "garbage"):
            with self.subTest(summary_status=bad_status):
                sum_path = self.write_summary(status="pass")
                payload = json.loads(sum_path.read_text(encoding="utf-8"))
                if bad_status is None:
                    del payload["status"]
                else:
                    payload["status"] = bad_status
                sum_path.write_text(json.dumps(payload), encoding="utf-8")
                rc, res = N20.evaluate_panel(
                    scenes=self.scenes,
                    state_dir=self.state_dir,
                    baseline_path=self.baseline_path,
                    thresholds=self.thresholds,
                    summary_path=sum_path,
                    expected_engine_sha=self.engine_sha,
                    run_id=f"bad-status-{bad_status}",
                    now_dt=self.now,
                )
                self.assertEqual(rc, 1)
                self.assertIn("play_failure", {a["kind"] for a in res["alerts"]})

        # Per-scene status="fail" carrying failure detail while report looks clean.
        bad_scene_sum = self.write_summary(status="pass")
        payload = json.loads(bad_scene_sum.read_text(encoding="utf-8"))
        payload["scenes"][4]["status"] = "fail"
        payload["scenes"][4]["failures"] = ["app exited with status -6"]
        bad_scene_sum.write_text(json.dumps(payload), encoding="utf-8")
        no_write_state = self.root / "no-write-on-scene-fail"
        rc_sf, res_sf = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=no_write_state,
            baseline_path=no_write_state / "baseline.json",
            thresholds=self.thresholds,
            summary_path=bad_scene_sum,
            expected_engine_sha=self.engine_sha,
            write_baseline_mode=True,
            run_id="scene-fail-saved",
            now_dt=self.now,
        )
        self.assertEqual(rc_sf, 1)
        self.assertFalse((no_write_state / "baseline.json").exists())
        self.assertEqual(res_sf["panel_scenes_present"], 19)
        self.assertFalse(res_sf["games"]["panel_game_05"]["play_ok"])
        self.assertTrue(
            any(
                a["scene_id"] == "panel_game_05" and a["kind"] == "play_failure" and "-6" in a["summary"]
                for a in res_sf["alerts"]
            ),
            res_sf["alerts"],
        )

    def test_b1_partial_panel_without_expected_count_extra_games_and_freshness(self):
        self.bootstrap_baseline()

        # 1. 3-of-20 partial panel WITHOUT `--expected-count` MUST alert incomplete_panel
        # for all 17 missing baseline games.
        three_scenes = self.scenes[:3]
        omit_17 = {s.scene_id for s in self.scenes[3:]}
        sum_3 = self.write_summary(omit=omit_17)
        rc_partial, res_partial = N20.evaluate_panel(
            scenes=three_scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=sum_3,
            expected_count=None,
            expected_engine_sha=self.engine_sha,
            run_id="partial-3-of-20",
            now_dt=self.now,
        )
        self.assertEqual(rc_partial, 1)
        self.assertEqual(res_partial["panel_scenes_expected"], 20)
        missing_alerts = {a["scene_id"] for a in res_partial["alerts"] if a["kind"] == "incomplete_panel"}
        self.assertEqual(missing_alerts, omit_17)

        # 2. `--check-freshness` against the 20-game baseline MUST reject a forged "3 of 3"
        # passing history entry even when `--expected-count` is omitted.
        forged_state = self.root / "forged-3-of-3"
        forged_state.mkdir()
        (forged_state / "baseline.json").write_bytes(self.baseline_path.read_bytes())
        base_games = json.loads(self.baseline_path.read_text(encoding="utf-8"))["games"]
        forged_history = {
            "schema": N20.HISTORY_SCHEMA_V1,
            "run_id": "forged-3-of-3",
            "recorded_at": N20.format_utc(self.now),
            "generated_at": N20.format_utc(self.now),
            "stale_hours": 0.0,
            "engine_sha": self.engine_sha,
            "panel_scenes_expected": 3,
            "panel_scenes_present": 3,
            "status": "pass",
            "alert_count": 0,
            "games": {sid: base_games[sid] for sid in sorted(base_games)[:3]},
        }
        (forged_state / "history.jsonl").write_text(json.dumps(forged_history) + "\n", encoding="utf-8")
        rc_fresh, res_fresh = N20.check_freshness(
            state_dir=forged_state,
            max_age_hours=36.0,
            expected_count=None,
            now_dt=self.now + timedelta(hours=1),
        )
        self.assertEqual(rc_fresh, 1)
        self.assertEqual(res_fresh["panel_scenes_expected"], 20)
        self.assertIn("incomplete_panel", {a["kind"] for a in res_fresh["alerts"]})

        # 3. Extra scene in summary (including a crashed extra game) AND extra file in
        # reports_dir MUST alert loudly.
        extra_sum = self.write_summary()
        payload = json.loads(extra_sum.read_text(encoding="utf-8"))
        payload["scenes"].append({
            "id": "rogue_extra_game",
            "status": "fail",
            "elapsed_secs": 0.5,
            "report": None,
            "failures": ["app exited with status -6"],
        })
        extra_sum.write_text(json.dumps(payload), encoding="utf-8")
        rc_extra, res_extra = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=extra_sum,
            expected_engine_sha=self.engine_sha,
            run_id="extra-crashed-game",
            now_dt=self.now,
        )
        self.assertEqual(rc_extra, 1)
        extra_kinds = {a["kind"] for a in res_extra["alerts"] if a["scene_id"] == "rogue_extra_game"}
        self.assertIn("corrupt_report", extra_kinds)
        self.assertIn("play_failure", extra_kinds)

        rep_dir = self.write_clean_reports()
        (rep_dir / "rogue_dir_game.report.json").write_text(json.dumps(self.make_report("panel_game_01")), encoding="utf-8")
        rc_edir, res_edir = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            reports_dir=rep_dir,
            expected_engine_sha=self.engine_sha,
            run_id="extra-dir-report",
            now_dt=self.now,
        )
        self.assertEqual(rc_edir, 1)
        self.assertTrue(
            any(a["scene_id"] == "rogue_dir_game" and a["kind"] == "corrupt_report" for a in res_edir["alerts"]),
            res_edir["alerts"],
        )

    def test_b1_future_timestamps_max_age_validation_and_baseline_schema(self):
        self.bootstrap_baseline()

        # 1. Future +10y generated_at MUST fail in BOTH evaluate_panel and check_freshness;
        # small clock skew (+120s <= 300s) still passes cleanly.
        future_dt = self.now + timedelta(days=3650)
        rc_fut, res_fut = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=self.write_summary(generated_at=future_dt),
            expected_engine_sha=self.engine_sha,
            run_id="future-10y",
            now_dt=self.now,
        )
        self.assertEqual(rc_fut, 1)
        self.assertIn("stale_run", {a["kind"] for a in res_fut["alerts"]})

        rc_skew, res_skew = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=self.write_summary(generated_at=self.now + timedelta(seconds=120)),
            expected_engine_sha=self.engine_sha,
            run_id="small-clock-skew",
            now_dt=self.now,
        )
        self.assertEqual(rc_skew, 0, res_skew["alerts"])

        # History entry dated +10y in the future MUST fail check_freshness.
        rc_cfut, res_cfut = N20.check_freshness(
            state_dir=self.state_dir,
            max_age_hours=36.0,
            now_dt=self.now - timedelta(days=3650),
        )
        self.assertEqual(rc_cfut, 1)
        self.assertIn("stale_run", {a["kind"] for a in res_cfut["alerts"]})

        # 2. Non-finite or <= 0 max_age_hours MUST raise ValueError (and CLI exits 2).
        for bad_age in (float("nan"), float("inf"), float("-inf"), 0.0, -5.0, True):
            with self.subTest(bad_age=bad_age):
                with self.assertRaises(ValueError):
                    N20.AlertThresholds(max_age_hours=bad_age)
                with self.assertRaises(ValueError):
                    N20.check_freshness(state_dir=self.state_dir, max_age_hours=bad_age, now_dt=self.now)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--check-freshness", "--state-dir", str(self.state_dir), "--max-age-hours", "nan"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 2)

        # 3. Corrupt baseline entries (play_ok=False, bool shares, empty pin_hashes, inverted timing)
        # MUST be rejected loudly as corrupt_report.
        clean_base = json.loads(self.baseline_path.read_text(encoding="utf-8"))
        bad_mutations = [
            ("play_ok_false", {"play_ok": False}),
            ("bool_native_share", {"play_native_share": True}),
            ("bool_hd_pct", {"hd_pct": False}),
            ("empty_pin_hashes", {"pin_hashes": {}}),
            ("empty_hd_pin_hashes", {"hd_pin_hashes": {}}),
            ("p50_gt_p95", {"emulation_ms_p50": 9.0, "emulation_ms_p95": 5.0}),
            ("bool_scale", {"scale": True}),
        ]
        for label, mut in bad_mutations:
            with self.subTest(baseline_case=label):
                corrupted = json.loads(json.dumps(clean_base))
                corrupted["games"]["panel_game_01"].update(mut)
                bad_base_path = self.root / f"bad-baseline-{label}.json"
                bad_base_path.write_text(json.dumps(corrupted), encoding="utf-8")
                with self.assertRaises(ValueError):
                    N20.load_baseline(bad_base_path)
                rc_cb, res_cb = N20.evaluate_panel(
                    scenes=self.scenes,
                    state_dir=self.state_dir,
                    baseline_path=bad_base_path,
                    thresholds=self.thresholds,
                    summary_path=self.write_summary(),
                    expected_engine_sha=self.engine_sha,
                    run_id=f"bad-base-{label}",
                    now_dt=self.now,
                )
                self.assertEqual(rc_cb, 1)
                self.assertIn("corrupt_report", {a["kind"] for a in res_cb["alerts"]})

    def test_contradictory_pass_status_with_non_empty_failures_alerts_and_blocks_baseline(self):
        """Contradictory `status: 'pass'` alongside non-empty (or malformed) `failures` at
        either the summary level OR any scene entry MUST fail closed, emit `corrupt_report`,
        and refuse `--write-baseline` for BOTH saved summaries and live `--bin` runs."""
        self.bootstrap_baseline()
        baseline_bytes_before = self.baseline_path.read_bytes()

        # 1. Saved summary: summary-level status="pass" + non-empty failures (including blank string)
        # AND malformed non-list failures.
        for label, bad_failures, expect_play_failure in (
            ("summary_non_empty_failure", ["unexpected runner error"], True),
            ("summary_blank_string_failure", [""], False),
            ("summary_malformed_failures", "not-a-list", False),
        ):
            with self.subTest(saved=label):
                sum_path = self.write_summary(status="pass")
                payload = json.loads(sum_path.read_text(encoding="utf-8"))
                payload["failures"] = bad_failures
                sum_path.write_text(json.dumps(payload), encoding="utf-8")

                # Must alert against existing baseline AND refuse --write-baseline (fresh and overwrite).
                rc, res = N20.evaluate_panel(
                    scenes=self.scenes,
                    state_dir=self.state_dir,
                    baseline_path=self.baseline_path,
                    thresholds=self.thresholds,
                    summary_path=sum_path,
                    expected_engine_sha=self.engine_sha,
                    run_id=f"saved-{label}",
                    now_dt=self.now,
                )
                self.assertEqual(rc, 1)
                panel_kinds = {a["kind"] for a in res["alerts"] if a["scene_id"] == "__panel__"}
                self.assertIn("corrupt_report", panel_kinds, res["alerts"])
                if expect_play_failure:
                    self.assertIn("play_failure", panel_kinds, res["alerts"])

                fresh_state = self.root / f"no-base-{label}"
                rc_wb, _ = N20.evaluate_panel(
                    scenes=self.scenes,
                    state_dir=fresh_state,
                    baseline_path=fresh_state / "baseline.json",
                    thresholds=self.thresholds,
                    summary_path=sum_path,
                    expected_engine_sha=self.engine_sha,
                    write_baseline_mode=True,
                    run_id=f"wb-fresh-{label}",
                    now_dt=self.now,
                )
                self.assertEqual(rc_wb, 1)
                self.assertFalse((fresh_state / "baseline.json").exists())

                rc_ow, _ = N20.evaluate_panel(
                    scenes=self.scenes,
                    state_dir=self.state_dir,
                    baseline_path=self.baseline_path,
                    thresholds=self.thresholds,
                    summary_path=sum_path,
                    expected_engine_sha=self.engine_sha,
                    write_baseline_mode=True,
                    run_id=f"wb-overwrite-{label}",
                    now_dt=self.now,
                )
                self.assertEqual(rc_ow, 1)
                self.assertEqual(self.baseline_path.read_bytes(), baseline_bytes_before)

        # 2. Saved summary: scene-level status="pass" + non-empty failures (even with clean report).
        for label, bad_failures, expect_play_failure in (
            ("scene_non_empty_failure", ["app exited with status 1"], True),
            ("scene_blank_string_failure", [""], False),
        ):
            with self.subTest(saved=label):
                sum_path = self.write_summary(status="pass")
                payload = json.loads(sum_path.read_text(encoding="utf-8"))
                payload["scenes"][2]["status"] = "pass"
                payload["scenes"][2]["failures"] = bad_failures
                sum_path.write_text(json.dumps(payload), encoding="utf-8")

                fresh_state = self.root / f"no-base-{label}"
                rc, res = N20.evaluate_panel(
                    scenes=self.scenes,
                    state_dir=fresh_state,
                    baseline_path=fresh_state / "baseline.json",
                    thresholds=self.thresholds,
                    summary_path=sum_path,
                    expected_engine_sha=self.engine_sha,
                    write_baseline_mode=True,
                    run_id=f"saved-{label}",
                    now_dt=self.now,
                )
                self.assertEqual(rc, 1)
                self.assertFalse((fresh_state / "baseline.json").exists())
                self.assertEqual(res["panel_scenes_present"], 19)
                self.assertFalse(res["games"]["panel_game_03"]["play_ok"])
                s3_kinds = {a["kind"] for a in res["alerts"] if a["scene_id"] == "panel_game_03"}
                self.assertIn("corrupt_report", s3_kinds, res["alerts"])
                if expect_play_failure:
                    self.assertIn("play_failure", s3_kinds, res["alerts"])

        # 3. Live `--bin` runs via `N20.main` returning contradictory summaries (both summary-level
        # and scene-level) MUST alert with `corrupt_report` and refuse `--write-baseline`.
        two_scenes = self.root / "panel-2-contradictory.json"
        two_scenes.write_text(
            json.dumps({"schema": CAP.SCENES_SCHEMA_V1, "scenes": self.scene_entries[:2]}),
            encoding="utf-8",
        )
        dummy_bin = self.root / "dummy_fn64"
        dummy_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        dummy_bin.chmod(0o700)

        for mode in ("live_summary_contradiction", "live_scene_contradiction"):
            with self.subTest(live=mode):
                rep1 = self.make_report("panel_game_01")
                rep2 = self.make_report("panel_game_02")
                fake_summary = {
                    "schema": CAP.SUMMARY_SCHEMA_V1,
                    "status": "pass",
                    "generated_at": N20.format_utc(self.now),
                    "host_check": "quiet",
                    "platform": "darwin",
                    "expected_engine_sha": self.engine_sha,
                    "scenes": [
                        {"id": "panel_game_01", "status": "pass", "elapsed_secs": 1.0, "report": rep1, "failures": []},
                        {"id": "panel_game_02", "status": "pass", "elapsed_secs": 1.0, "report": rep2, "failures": []},
                    ],
                    "failures": [],
                    "_raw_reports": {"panel_game_01": rep1, "panel_game_02": rep2},
                }
                if mode == "live_summary_contradiction":
                    fake_summary["failures"] = ["summary invariant violated"]
                else:
                    fake_summary["scenes"][1]["failures"] = ["app exited with status 1"]

                live_state = self.root / f"live-state-{mode}"
                with (
                    patch.object(CAP, "run_suite", return_value=(True, fake_summary)),
                    contextlib.redirect_stdout(io.StringIO()) as out,
                    contextlib.redirect_stderr(io.StringIO()),
                ):
                    rc = N20.main([
                        "--scenes", str(two_scenes),
                        "--bin", str(dummy_bin),
                        "--state-dir", str(live_state),
                        "--write-baseline",
                        "--expected-count", "2",
                        "--expected-engine-sha", self.engine_sha,
                        "--run-id", mode,
                        "--format", "json",
                    ])
                self.assertEqual(rc, 1)
                self.assertFalse((live_state / "baseline.json").exists())
                doc = json.loads(out.getvalue())
                expected_sid = "__panel__" if mode == "live_summary_contradiction" else "panel_game_02"
                kinds = {a["kind"] for a in doc["alerts"] if a["scene_id"] == expected_sid}
                self.assertIn("corrupt_report", kinds, doc["alerts"])
                if mode == "live_scene_contradiction":
                    self.assertFalse(doc["games"]["panel_game_02"]["play_ok"])
                    self.assertEqual(doc["panel_scenes_present"], 1)

        # 4. Contradictory history entry (`status: "pass"` with `alert_count > 0`) MUST fail
        # `check_freshness` with `corrupt_report`.
        contradict_hist_state = self.root / "contradict-history"
        contradict_hist_state.mkdir()
        (contradict_hist_state / "baseline.json").write_bytes(baseline_bytes_before)
        base_games = json.loads(baseline_bytes_before.decode("utf-8"))["games"]
        (contradict_hist_state / "history.jsonl").write_text(
            json.dumps({
                "schema": N20.HISTORY_SCHEMA_V1,
                "run_id": "contradict-hist",
                "recorded_at": N20.format_utc(self.now),
                "generated_at": N20.format_utc(self.now),
                "stale_hours": 0.0,
                "engine_sha": self.engine_sha,
                "panel_scenes_expected": self.PANEL_SIZE,
                "panel_scenes_present": self.PANEL_SIZE,
                "status": "pass",
                "alert_count": 2,
                "games": base_games,
            }) + "\n",
            encoding="utf-8",
        )
        rc_ch, res_ch = N20.check_freshness(
            state_dir=contradict_hist_state,
            max_age_hours=36.0,
            now_dt=self.now + timedelta(hours=1),
        )
        self.assertEqual(rc_ch, 1)
        self.assertIn("corrupt_report", {a["kind"] for a in res_ch["alerts"]})

    def test_truthful_scoreboard_six_variants_pal_and_bursty_gap(self):
        """FN64-623: Prove all 6 synthetic variants + 50Hz PAL + bursty-gap + absolute <=16.67ms
        product verdict + effective CPU lane identity pass/fail accurately in nightly-20-card.py."""
        self.bootstrap_baseline()

        # 1. 300-field control -> PASS with both denominators, submission_coverage=1.0, native lane, <=16.67ms.
        rc_ctrl, res_ctrl = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=self.write_summary(),
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="scoreboard-control",
            now_dt=self.now,
        )
        self.assertEqual(rc_ctrl, 0, res_ctrl["alerts"])
        g1 = res_ctrl["games"]["panel_game_01"]
        self.assertEqual(g1["metrics_schema"], N20.APM.METRICS_SCHEMA)
        self.assertEqual(g1["hd_per_field"], 292 / 300)
        self.assertEqual(g1["hd_per_submission"], 292 / 300)
        self.assertEqual(g1["submission_coverage"], 1.0)
        self.assertEqual(g1["effective_cpu_lane"], "dynamic")
        self.assertEqual(g1["play_native_share"], 0.0)
        self.assertTrue(g1["emulation_within_16_67ms"])
        self.assertEqual(g1["product_verdict"], "pass")

        # 2-6. Failing synthetic variants + bursty-gap + absolute <=16.67ms budget breach.
        failing_cases = [
            (
                "slow_wall_29_9_fps",
                {"wall_ms": {"p50": 33.4, "p95": 34.5, "max": 36.0, "worst_second_fps": 29.9}},
                {"worst_second_fps_below_target", "worst_second_fps_drop"},
            ),
            (
                "sparse_75_of_300_submits",
                {"submitted_presents": 75, "unique_presents": 75, "hd_fields": 73, "ws_fields": 73},
                {"submission_coverage_low", "submission_coverage_drop", "hd_pct_drop", "ws_pct_drop"},
            ),
            (
                "combined_slow_and_sparse",
                {
                    "submitted_presents": 75,
                    "unique_presents": 75,
                    "hd_fields": 73,
                    "ws_fields": 73,
                    "wall_ms": {"p50": 33.4, "p95": 34.5, "max": 36.0, "worst_second_fps": 29.9},
                },
                {
                    "submission_coverage_low",
                    "submission_coverage_drop",
                    "worst_second_fps_below_target",
                    "worst_second_fps_drop",
                    "hd_pct_drop",
                    "ws_pct_drop",
                },
            ),
            (
                "zero_submits",
                {"submitted_presents": 0, "unique_presents": 0, "hd_fields": 0, "ws_fields": 0},
                {"submission_coverage_low"},
            ),
            (
                "2x_emu",
                {
                    "emulation_ms": {"p50": 8.0, "p95": 11.0, "max": 14.0, "mean": 8.4},
                    "emulation_cpu_ms": {"p50": 7.0, "p95": 9.6, "max": 12.0, "mean": 7.2},
                },
                {
                    "emulation_ms_p50_regression",
                    "emulation_ms_p95_regression",
                    "emulation_cpu_ms_p50_regression",
                    "emulation_cpu_ms_p95_regression",
                },
            ),
            (
                "bursty_cadence_gap",
                {"wall_ms": {"p50": 16.67, "p95": 17.4, "max": 120.0, "worst_second_fps": 48.0}},
                {"worst_second_fps_below_target", "worst_second_fps_drop"},
            ),
            (
                "bursty_present_drop",
                {"submitted_presents": 260, "unique_presents": 180, "hd_fields": 254, "ws_fields": 254},
                {"submission_coverage_low", "submission_coverage_drop", "hd_pct_drop", "ws_pct_drop"},
            ),
            (
                "absolute_16_67ms_budget_breach",
                {
                    "emulation_ms": {"p50": 15.2, "p95": 17.4, "max": 19.0, "mean": 15.8},
                    "emulation_cpu_ms": {"p50": 14.0, "p95": 16.9, "max": 18.2, "mean": 14.6},
                },
                {"emulation_budget_exceeded", "emulation_cpu_budget_exceeded"},
            ),
        ]
        for label, mutation, expected_kinds in failing_cases:
            with self.subTest(variant=label):
                summary = self.write_summary(overrides_by_scene={"panel_game_07": mutation})
                rc, res = N20.evaluate_panel(
                    scenes=self.scenes,
                    state_dir=self.state_dir,
                    baseline_path=self.baseline_path,
                    thresholds=self.thresholds,
                    summary_path=summary,
                    expected_count=self.PANEL_SIZE,
                    expected_engine_sha=self.engine_sha,
                    run_id=f"scoreboard-{label}",
                    now_dt=self.now,
                )
                self.assertEqual(rc, 1, f"{label} unexpectedly passed")
                got_kinds = {a["kind"] for a in res["alerts"] if a["scene_id"] == "panel_game_07"}
                self.assertTrue(
                    expected_kinds.issubset(got_kinds),
                    f"{label}: expected {expected_kinds} subset of {got_kinds}, alerts={res['alerts']}",
                )
                if label == "sparse_75_of_300_submits":
                    g7 = res["games"]["panel_game_07"]
                    self.assertEqual(g7["hd_per_field_pct"], round(100.0 * 73 / 300, 2))
                    self.assertEqual(g7["hd_per_submission_pct"], round(100.0 * 73 / 75, 2))
                    self.assertEqual(g7["submission_coverage"], 0.25)
                    self.assertEqual(g7["product_verdict"], "fail")
                # Absolute failures must also block `--write-baseline` on a fresh state dir!
                if label != "2x_emu":
                    wb_state = self.root / f"wb-block-{label}"
                    rc_wb, _ = N20.evaluate_panel(
                        scenes=self.scenes,
                        state_dir=wb_state,
                        baseline_path=wb_state / "baseline.json",
                        thresholds=self.thresholds,
                        summary_path=summary,
                        expected_count=self.PANEL_SIZE,
                        expected_engine_sha=self.engine_sha,
                        write_baseline_mode=True,
                        run_id=f"wb-block-{label}",
                        now_dt=self.now,
                    )
                    self.assertEqual(rc_wb, 1, f"{label} must block baseline write")
                    self.assertFalse((wb_state / "baseline.json").exists())

        # 50 Hz PAL panel case: 49.8 fps PASS, 45.0 fps FAIL.
        pal_entries = [dict(e, target_hz=50) for e in self.scene_entries[:2]]
        pal_manifest = self.root / "panel-pal.json"
        pal_manifest.write_text(
            json.dumps({"schema": CAP.SCENES_SCHEMA_V1, "scenes": pal_entries}),
            encoding="utf-8",
        )
        pal_scenes = CAP.load_scenes(pal_manifest)
        pal_state = self.root / "pal-state"
        pal_overrides = {
            e["id"]: {
                "wall_ms": {"p50": 20.0, "p95": 20.4, "max": 22.0, "worst_second_fps": 49.8},
                "emulation_ms": {"p50": 4.2, "p95": 6.0, "max": 7.5, "mean": 4.5},
            }
            for e in pal_entries
        }
        pal_sum_ok = self.write_summary(
            overrides_by_scene=pal_overrides,
            omit={e["id"] for e in self.scene_entries[2:]},
        )
        rc_pal_base, res_pal_base = N20.evaluate_panel(
            scenes=pal_scenes,
            state_dir=pal_state,
            baseline_path=pal_state / "baseline.json",
            thresholds=self.thresholds,
            summary_path=pal_sum_ok,
            expected_count=2,
            expected_engine_sha=self.engine_sha,
            write_baseline_mode=True,
            run_id="pal-baseline",
            now_dt=self.now,
        )
        self.assertEqual(rc_pal_base, 0, res_pal_base["alerts"])
        self.assertEqual(res_pal_base["games"]["panel_game_01"]["target_hz"], 50)
        self.assertEqual(res_pal_base["games"]["panel_game_01"]["product_verdict"], "pass")

        pal_slow_overrides = dict(pal_overrides)
        pal_slow_overrides["panel_game_02"] = {
            "wall_ms": {"p50": 22.2, "p95": 23.0, "max": 25.0, "worst_second_fps": 45.0},
            "emulation_ms": {"p50": 4.2, "p95": 6.0, "max": 7.5, "mean": 4.5},
        }
        pal_sum_slow = self.write_summary(
            overrides_by_scene=pal_slow_overrides,
            omit={e["id"] for e in self.scene_entries[2:]},
        )
        rc_pal_slow, res_pal_slow = N20.evaluate_panel(
            scenes=pal_scenes,
            state_dir=pal_state,
            baseline_path=pal_state / "baseline.json",
            thresholds=self.thresholds,
            summary_path=pal_sum_slow,
            expected_count=2,
            expected_engine_sha=self.engine_sha,
            run_id="pal-slow",
            now_dt=self.now,
        )
        self.assertEqual(rc_pal_slow, 1)
        pal_kinds = {a["kind"] for a in res_pal_slow["alerts"] if a["scene_id"] == "panel_game_02"}
        self.assertIn("worst_second_fps_below_target", pal_kinds)
        self.assertIn("worst_second_fps_drop", pal_kinds)

        # R2-B1: Unrounded boundary checks (59.496 fps, 49.496 fps, 16.6704 ms MUST FAIL and block baseline).
        for label, target_scenes, mut, expected_kind in (
            (
                "unrounded_59_496_60hz",
                self.scenes,
                {"wall_ms": {"p50": 16.67, "p95": 17.0, "max": 18.0, "worst_second_fps": 59.496}},
                "worst_second_fps_below_target",
            ),
            (
                "unrounded_16_6704_60hz",
                self.scenes,
                {"emulation_ms": {"p50": 10.0, "p95": 16.6704, "max": 18.0, "mean": 11.0}},
                "emulation_budget_exceeded",
            ),
        ):
            with self.subTest(edge=label):
                edge_state = self.root / f"edge-{label}"
                rc_edge, res_edge = N20.evaluate_panel(
                    scenes=target_scenes,
                    state_dir=edge_state,
                    baseline_path=edge_state / "baseline.json",
                    thresholds=self.thresholds,
                    summary_path=self.write_summary(overrides_by_scene={"panel_game_01": mut}),
                    expected_count=len(target_scenes),
                    expected_engine_sha=self.engine_sha,
                    write_baseline_mode=True,
                    run_id=label,
                    now_dt=self.now,
                )
                self.assertEqual(rc_edge, 1)
                self.assertFalse((edge_state / "baseline.json").exists())
                self.assertIn(expected_kind, {a["kind"] for a in res_edge["alerts"] if a["scene_id"] == "panel_game_01"})

        # R2-B2: Weakening AlertThresholds overrides MUST NOT disable unconditional regional floors.
        weak_thr = N20.AlertThresholds(
            min_worst_second_fps=25.0,
            max_emulation_p95_ms=30.0,
            min_submission_coverage=0.1,
        )
        rc_weak, res_weak = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=self.state_dir,
            baseline_path=self.baseline_path,
            thresholds=weak_thr,
            summary_path=self.write_summary(
                overrides_by_scene={
                    "panel_game_02": {
                        "wall_ms": {"p50": 33.4, "p95": 34.5, "max": 36.0, "worst_second_fps": 29.9},
                        "emulation_ms": {"p50": 18.0, "p95": 22.0, "max": 24.0, "mean": 19.0},
                        "submitted_presents": 75,
                        "unique_presents": 75,
                        "hd_fields": 73,
                        "ws_fields": 73,
                    }
                }
            ),
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="weak-thresholds-blocked",
            now_dt=self.now,
        )
        self.assertEqual(rc_weak, 1)
        wk_kinds = {a["kind"] for a in res_weak["alerts"] if a["scene_id"] == "panel_game_02"}
        self.assertTrue(
            {"worst_second_fps_below_target", "emulation_budget_exceeded", "submission_coverage_low"}.issubset(wk_kinds),
            wk_kinds,
        )

        # R2-B4: Malformed nightly baselines (missing worst_second_fps, bool native_instructions,
        # wrong metrics_version) MUST be rejected by load_baseline.
        clean_base = json.loads(self.baseline_path.read_text(encoding="utf-8"))
        for bad_lbl, mut_fn in (
            ("missing_worst_fps", lambda g: g.pop("wall_ms_worst_second_fps", None)),
            ("bool_native_ins", lambda g: g.update(native_instructions=False, play_native_instructions=0)),
            ("wrong_metrics_version", lambda g: g.update(metrics_version=99)),
        ):
            with self.subTest(bad_baseline=bad_lbl):
                corrupted = json.loads(json.dumps(clean_base))
                mut_fn(corrupted["games"]["panel_game_01"])
                bp = self.root / f"corrupt-{bad_lbl}.json"
                bp.write_text(json.dumps(corrupted), encoding="utf-8")
                with self.assertRaises(ValueError):
                    N20.load_baseline(bp)

        # R3-B2: Stricter per-scene thresholds in manifest MUST be enforced by nightly-20-card.py
        # (including blocking --write-baseline when 59.8 fps / 5.5 ms fails 59.9 fps / 5.0 ms).
        strict_entries = [dict(e) for e in self.scene_entries[:2]]
        strict_entries[0]["thresholds"] = {"min_worst_second_fps": 59.9, "max_emulation_p95_ms": 5.0}
        strict_manifest = self.root / "panel-strict-scene.json"
        strict_manifest.write_text(
            json.dumps({"schema": CAP.SCENES_SCHEMA_V1, "scenes": strict_entries}),
            encoding="utf-8",
        )
        strict_scenes = CAP.load_scenes(strict_manifest)
        strict_state = self.root / "strict-scene-state"
        strict_sum = self.write_summary(omit={e["id"] for e in self.scene_entries[2:]})
        rc_strict, res_strict = N20.evaluate_panel(
            scenes=strict_scenes,
            state_dir=strict_state,
            baseline_path=strict_state / "baseline.json",
            thresholds=self.thresholds,
            summary_path=strict_sum,
            expected_count=2,
            expected_engine_sha=self.engine_sha,
            write_baseline_mode=True,
            run_id="strict-scene-overrides",
            now_dt=self.now,
        )
        self.assertEqual(rc_strict, 1)
        self.assertFalse((strict_state / "baseline.json").exists())
        strict_kinds = {a["kind"] for a in res_strict["alerts"] if a["scene_id"] == "panel_game_01"}
        self.assertIn("worst_second_fps_below_target", strict_kinds)
        self.assertIn("emulation_budget_exceeded", strict_kinds)

        # R3-New: Saved report carrying incompatible metrics_version=99 MUST record corrupt_report
        # alert + history entry cleanly (never abort with an uncaught ValueError).
        bad_ver_state = self.root / "bad-metrics-ver-state"
        rc_bv, res_bv = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=bad_ver_state,
            baseline_path=self.baseline_path,
            thresholds=self.thresholds,
            summary_path=self.write_summary(overrides_by_scene={"panel_game_01": {"metrics_version": 99}}),
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="saved-bad-metrics-version",
            now_dt=self.now,
        )
        self.assertEqual(rc_bv, 1)
        self.assertIn("corrupt_report", {a["kind"] for a in res_bv["alerts"] if a["scene_id"] == "panel_game_01"})
        self.assertTrue((bad_ver_state / "history.jsonl").is_file())

    def test_decision_30_dynamic_primary_and_explicit_native_mode_override(self):
        """Decision #30: default engine_mode is dynamic (play_native_share=0 passes cleanly),
        while explicit --expected-engine-mode native enforces native lane & share drops strictly."""
        # 1. Default scenes omit engine_mode -> dynamic-primary.
        self.assertTrue(all(s.engine_mode == "dynamic" for s in self.scenes))
        self.bootstrap_baseline()
        base_doc = N20.load_baseline(self.baseline_path)
        self.assertEqual(base_doc["games"]["panel_game_01"]["effective_cpu_lane"], "dynamic")
        self.assertEqual(base_doc["games"]["panel_game_01"]["play_native_share"], 0.0)

        # 2. Opt-in native mode via expected_engine_mode='native' enforces native lane + share drops.
        native_scenes = CAP.load_scenes(self.scenes_path, expected_engine_mode="native")
        self.assertTrue(all(s.engine_mode == "native" for s in native_scenes))
        native_state = self.root / "native-state"
        native_baseline = native_state / "baseline.json"

        def write_native_summary(overrides_by_scene: dict[str, dict] | None = None) -> Path:
            overrides_by_scene = overrides_by_scene or {}
            entries = [
                {
                    "id": entry["id"],
                    "status": "pass",
                    "elapsed_secs": 1.2,
                    "report": self.make_report(
                        entry["id"],
                        **{"engine_mode": "native", **overrides_by_scene.get(entry["id"], {})},
                    ),
                    "failures": [],
                }
                for entry in self.scene_entries
            ]
            payload = {
                "schema": CAP.SUMMARY_SCHEMA_V1,
                "status": "pass",
                "generated_at": N20.format_utc(self.now),
                "host_check": "loadavg1=1.20 cpus=16 ratio=0.08",
                "platform": "darwin",
                "expected_engine_sha": self.engine_sha,
                "scenes": entries,
                "failures": [],
            }
            p = Path(tempfile.mkdtemp(prefix="nsum-", dir=self.root)) / "summary.json"
            p.write_text(json.dumps(payload), encoding="utf-8")
            return p

        rc_nb, res_nb = N20.evaluate_panel(
            scenes=native_scenes,
            state_dir=native_state,
            baseline_path=native_baseline,
            thresholds=self.thresholds,
            summary_path=write_native_summary(),
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            write_baseline_mode=True,
            run_id="native-baseline",
            now_dt=self.now,
        )
        self.assertEqual(rc_nb, 0, res_nb["alerts"])
        self.assertEqual(res_nb["games"]["panel_game_01"]["effective_cpu_lane"], "native")
        self.assertIn("Native % (diag)", N20.format_summary_markdown(res_nb))

        # Native-expected run MUST reject: dynamic report, zero native instructions, native share drops.
        for label, mut, expected_kind in (
            (
                "native_rejects_dynamic_report",
                {
                    "engine_mode": "dynamic",
                    "execution_lane": "dynamic",
                    "native_instructions": 0,
                    "play_native_instructions": 0,
                    "dynamic_instructions": 950_000,
                    "play_native_share": 0.0,
                    "non_idle_native_share": 0.0,
                },
                "cpu_lane_mismatch",
            ),
            (
                "native_rejects_zero_native",
                {
                    "native_instructions": 0,
                    "play_native_instructions": 0,
                    "dynamic_instructions": 950_000,
                    "play_native_share": 0.0,
                    "non_idle_native_share": 0.0,
                    "native_by_origin": {},
                },
                "native_share_drop",
            ),
            (
                "native_rejects_share_drop",
                {
                    "native_instructions": 852_000,
                    "dynamic_instructions": 98_000,
                    "play_native_instructions": 700_000,
                    "play_native_share": round(700_000 / 790_000, 6),
                    "non_idle_native_share": round(852_000 / 950_000, 6),
                    "native_by_origin": {"proven_resident": 640_000, "proven_overlay": 212_000},
                },
                "native_share_drop",
            ),
        ):
            with self.subTest(native_case=label):
                rc_n, res_n = N20.evaluate_panel(
                    scenes=native_scenes,
                    state_dir=native_state,
                    baseline_path=native_baseline,
                    thresholds=self.thresholds,
                    summary_path=write_native_summary({"panel_game_07": mut}),
                    expected_count=self.PANEL_SIZE,
                    expected_engine_sha=self.engine_sha,
                    run_id=f"native-{label}",
                    now_dt=self.now,
                )
                self.assertEqual(rc_n, 1)
                kinds = {a["kind"] for a in res_n["alerts"] if a["scene_id"] == "panel_game_07"}
                self.assertIn(expected_kind, kinds, res_n["alerts"])

        # Cross-mode baseline mismatch (dynamic run compared against native baseline) MUST alert!
        rc_cross, res_cross = N20.evaluate_panel(
            scenes=self.scenes,
            state_dir=native_state,
            baseline_path=native_baseline,
            thresholds=self.thresholds,
            summary_path=self.write_summary(),
            expected_count=self.PANEL_SIZE,
            expected_engine_sha=self.engine_sha,
            run_id="cross-mode-dyn-vs-nat",
            now_dt=self.now,
        )
        self.assertEqual(rc_cross, 1)
        self.assertIn("baseline_mismatch", {a["kind"] for a in res_cross["alerts"]})

        # 3. CLI `--expected-engine-mode native` and `--expected-engine-mode dynamic` end-to-end.
        cli_native_sum = write_native_summary()
        cli_state = self.root / "cli-native-state"
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            rc_cli_nat = N20.main([
                "--scenes", str(self.scenes_path),
                "--summary", str(cli_native_sum),
                "--state-dir", str(cli_state),
                "--expected-engine-mode", "native",
                "--expected-engine-sha", self.engine_sha,
                "--write-baseline",
                "--now-utc", N20.format_utc(self.now),
            ])
        self.assertEqual(rc_cli_nat, 0)
        # Same native summary evaluated WITHOUT --expected-engine-mode (defaults to dynamic) MUST fail!
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            rc_cli_def = N20.main([
                "--scenes", str(self.scenes_path),
                "--summary", str(cli_native_sum),
                "--state-dir", str(self.root / "cli-default-fail"),
                "--expected-engine-sha", self.engine_sha,
                "--write-baseline",
                "--now-utc", N20.format_utc(self.now),
            ])
        self.assertEqual(rc_cli_def, 1)
        # Manifest explicitly specifying engine_mode="native" can be overridden to dynamic via CLI.
        native_manifest = self.root / "panel-explicit-native.json"
        native_manifest.write_text(
            json.dumps({
                "schema": CAP.SCENES_SCHEMA_V1,
                "scenes": [dict(e, engine_mode="native") for e in self.scene_entries],
            }),
            encoding="utf-8",
        )
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            rc_cli_dyn_override = N20.main([
                "--scenes", str(native_manifest),
                "--summary", str(self.write_summary()),
                "--state-dir", str(self.root / "cli-dyn-override"),
                "--expected-engine-mode", "dynamic",
                "--expected-engine-sha", self.engine_sha,
                "--write-baseline",
                "--now-utc", N20.format_utc(self.now),
            ])
        self.assertEqual(rc_cli_dyn_override, 0)

        # 4. --check-freshness MUST enforce --expected-engine-mode and baseline-vs-history lane parity!
        fresh_now = self.now + timedelta(hours=1)
        # Dynamic history + dynamic baseline passes for omitted and --expected-engine-mode dynamic,
        # and FAILS for --expected-engine-mode native.
        rc_fd_ok, _ = N20.check_freshness(
            state_dir=self.state_dir, expected_engine_mode="dynamic", now_dt=fresh_now
        )
        self.assertEqual(rc_fd_ok, 0)
        rc_fd_nat, res_fd_nat = N20.check_freshness(
            state_dir=self.state_dir, expected_engine_mode="native", now_dt=fresh_now
        )
        self.assertEqual(rc_fd_nat, 1)
        self.assertIn("baseline_mismatch", {a["kind"] for a in res_fd_nat["alerts"]})

        # Native history + native baseline passes with --expected-engine-mode native,
        # and FAILS CLI `--check-freshness --expected-engine-mode dynamic`!
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            rc_cli_fn_ok = N20.main([
                "--check-freshness",
                "--state-dir", str(cli_state),
                "--expected-engine-mode", "native",
                "--now-utc", N20.format_utc(fresh_now),
            ])
            rc_cli_fn_bad = N20.main([
                "--check-freshness",
                "--state-dir", str(cli_state),
                "--expected-engine-mode", "dynamic",
                "--now-utc", N20.format_utc(fresh_now),
            ])
        self.assertEqual(rc_cli_fn_ok, 0)
        self.assertEqual(rc_cli_fn_bad, 1)

        # Native history entry paired with a DYNAMIC baseline MUST fail check_freshness even WITHOUT
        # passing --expected-engine-mode!
        mixed_state = self.root / "mixed-freshness-state"
        mixed_state.mkdir()
        (mixed_state / "baseline.json").write_bytes(self.baseline_path.read_bytes())
        (mixed_state / "history.jsonl").write_bytes((cli_state / "history.jsonl").read_bytes())
        rc_mix, res_mix = N20.check_freshness(state_dir=mixed_state, now_dt=fresh_now)
        self.assertEqual(rc_mix, 1)
        self.assertIn("cpu_lane_mismatch", {a["kind"] for a in res_mix["alerts"]})

        # Tampered history entry (play_ok=True, engine_mode=dynamic, execution_lane=native-overlays) MUST fail!
        tamper_state = self.root / "tamper-freshness-state"
        tamper_state.mkdir()
        (tamper_state / "baseline.json").write_bytes(self.baseline_path.read_bytes())
        latest_line = json.loads((self.state_dir / "history.jsonl").read_text().splitlines()[-1])
        latest_line["games"]["panel_game_01"]["execution_lane"] = "native-overlays"
        (tamper_state / "history.jsonl").write_text(json.dumps(latest_line) + "\n", encoding="utf-8")
        rc_tmp, res_tmp = N20.check_freshness(state_dir=tamper_state, now_dt=fresh_now)
        self.assertEqual(rc_tmp, 1)
        self.assertIn("cpu_lane_mismatch", {a["kind"] for a in res_tmp["alerts"]})

        # Malformed dynamic baseline stamped effective_cpu_lane="native" MUST fail load_baseline & check_freshness!
        bad_lane_base_state = self.root / "bad-lane-base-state"
        bad_lane_base_state.mkdir()
        bad_base = json.loads(self.baseline_path.read_text(encoding="utf-8"))
        bad_base["games"]["panel_game_01"]["effective_cpu_lane"] = "native"
        (bad_lane_base_state / "baseline.json").write_text(json.dumps(bad_base), encoding="utf-8")
        (bad_lane_base_state / "history.jsonl").write_bytes((self.state_dir / "history.jsonl").read_bytes())
        with self.assertRaises(ValueError):
            N20.load_baseline(bad_lane_base_state / "baseline.json")
        rc_blb, res_blb = N20.check_freshness(state_dir=bad_lane_base_state, now_dt=fresh_now)
        self.assertEqual(rc_blb, 1)
        self.assertIn("corrupt_report", {a["kind"] for a in res_blb["alerts"]})

        # Malformed dynamic history entries (play_native_share=None, play_native_share=10**400,
        # cpu_lane_consistent=None) MUST fail check_freshness with cpu_lane_mismatch AND
        # render default Markdown output cleanly without TypeError/OverflowError!
        for bad_hist_lbl, patch_kv, expected_cell in (
            ("null_share", {"play_native_share": None}, "| `panel_game_01` | PASS | `dynamic` | - |"),
            ("huge_int_share", {"play_native_share": 10**400}, "| `panel_game_01` | PASS | `dynamic` | - |"),
            ("null_lane_consistent", {"cpu_lane_consistent": None}, "| `panel_game_01` | PASS | `dynamic` | 0.0% |"),
        ):
            with self.subTest(malformed_history=bad_hist_lbl):
                bad_h_state = self.root / f"malformed-hist-{bad_hist_lbl}"
                bad_h_state.mkdir()
                (bad_h_state / "baseline.json").write_bytes(self.baseline_path.read_bytes())
                bad_line = json.loads((self.state_dir / "history.jsonl").read_text().splitlines()[-1])
                bad_line["games"]["panel_game_01"].update(patch_kv)
                (bad_h_state / "history.jsonl").write_text(json.dumps(bad_line) + "\n", encoding="utf-8")
                with contextlib.redirect_stdout(io.StringIO()) as bh_out, contextlib.redirect_stderr(io.StringIO()):
                    rc_bh = N20.main([
                        "--check-freshness",
                        "--state-dir", str(bad_h_state),
                        "--expected-engine-mode", "dynamic",
                        "--now-utc", N20.format_utc(fresh_now),
                    ])
                self.assertEqual(rc_bh, 1)
                self.assertIn("Nightly 20-Game Card: ALERT", bh_out.getvalue())
                self.assertIn(expected_cell, bh_out.getvalue())
                self.assertIn("cpu_lane_mismatch", bh_out.getvalue())

    def test_no_private_literals(self):
        forbidden = re.compile(
            "/" + "Users/" + "|" + "C:\\\\" + "Users\\\\" + r"|[0-9a-f]{64}|\.(z64|n64|v64|rtz)\b"
        )
        for path in (SCRIPT, Path(__file__), Path(__file__).with_name("app_play_metrics.py")):
            self.assertIsNone(forbidden.search(path.read_text(encoding="utf-8")), str(path))


if __name__ == "__main__":
    unittest.main()
