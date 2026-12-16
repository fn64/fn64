import json
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import library  # noqa: E402

A, B, TWIN = "a" * 64, "b" * 64, "c" * 64  # synthetic keys, not ROM hashes


def reel_run(first=33, frames=1800, source="full-x"):
    return library.ReelRun(source, Path("/nonexistent/video.mp4"), first, frames, 1.0)


def snaps(*fields):
    return ("stageD-x", [(f, Path(f"/nonexistent/snap-{f:05d}.png")) for f in fields])


class ShotPlanTests(unittest.TestCase):
    def test_legacy_video_rate_without_positive_metadata(self):
        for cap in [{}, {"fps": 0}, {"fps": -1}]:
            self.assertEqual(library.capture_fps(cap), 60)

    def test_pal_shots_use_the_recorded_video_rate_and_keep_source_fields(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ids = {A: A[:12]}
            play = root / "full-run" / "roms" / A / "play"
            hunt = root / "roms" / A[:12] / "hunt"
            for folder in (play, hunt):
                folder.mkdir(parents=True)
                (folder / "video.mp4").touch()
            cap = {"fps": 50, "first_non_black_field": 92, "frames_captured": 1400}
            (play / "record.json").write_text(json.dumps({"capture": cap}))
            (hunt / "capture.json").write_text(json.dumps(cap))
            (hunt / "trace.json").write_text(json.dumps({
                "schema": library.titletrace.TRACE_SCHEMA, "trace": {"candidate_fields": [3000]},
            }))
            reel = library.scan_reel(root, ids)[A[:12]]
            title = library.scan_hunts(root, ids)[A[:12]]
            shots, _, steady = library.shots_for(reel, snaps(1800), title)
            by_name = {s.name: s for s in shots}
            self.assertEqual(by_name["r-first"].second, 1.84)
            self.assertEqual(by_name["r-0025"].field, 1250)
            self.assertEqual(by_name["h-0060"].field, 3000)
            self.assertEqual(by_name[steady].second, 30)
            self.assertIn("1.840", library.ffmpeg_cmd("ff", by_name["r-first"], Path("o.jpg")))


    def test_reel_and_stage_d_give_first_and_a_stage_d_steady_frame(self):
        shots, first, steady = library.shots_for(reel_run(), snaps(1800, 3600))
        self.assertEqual(first, "r-first")
        self.assertEqual(steady, "d-0030")
        self.assertEqual([s.name for s in shots], ["r-first", "r-0005", "r-0010", "r-0015", "r-0020", "r-0025", "d-0030", "d-0060"])
        self.assertEqual(shots[0].second, 33 / 60)

    def test_reel_alone_steadies_on_the_25_second_frame(self):
        _, first, steady = library.shots_for(reel_run(), None)
        self.assertEqual((first, steady), ("r-first", "r-0025"))

    def test_a_truncated_reel_steadies_on_its_last_frame(self):
        shots, _, steady = library.shots_for(reel_run(frames=700), None)
        self.assertEqual(steady, "r-last")
        self.assertEqual([s.name for s in shots], ["r-first", "r-0005", "r-0010", "r-last"])

    def test_steps_before_the_first_rendered_field_are_skipped(self):
        shots, _, _ = library.shots_for(reel_run(first=700), None)
        self.assertEqual([s.name for s in shots][:2], ["r-first", "r-0015"])

    def test_a_black_capture_has_no_shots(self):
        self.assertEqual(library.shots_for(reel_run(first=None), None), ([], None, None))

    def test_stage_d_alone_still_has_a_steady_frame(self):
        shots, first, steady = library.shots_for(None, snaps(1800))
        self.assertEqual((first, steady, [s.name for s in shots]), (None, "d-0030", ["d-0030"]))


class ScanTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def reel_record(self, run, rom, first, mtime):
        play = self.root / run / "roms" / rom / "play"
        play.mkdir(parents=True)
        (play / "video.mp4").write_bytes(b"")
        record = play / "record.json"
        record.write_text(json.dumps({"capture": {"first_non_black_field": first, "frames_captured": 900}}))
        os.utime(record, (mtime, mtime))

    def test_reel_prefers_a_run_that_rendered_over_a_newer_blank_one(self):
        ids = {A[:12]: A[:12]}
        self.reel_record("full-old", A[:12], 40, 100)
        self.reel_record("full-new", A[:12], None, 200)
        run = library.scan_reel(self.root, ids)[A[:12]]
        self.assertEqual((run.source, run.first_field), ("full-old", 40))

    def test_reel_maps_a_byte_order_twin_onto_its_rom_key(self):
        self.reel_record("full-x", TWIN[:12], 7, 100)
        self.assertEqual(list(library.scan_reel(self.root, {A[:12]: A[:12], TWIN[:12]: A[:12]})), [A[:12]])

    def test_a_capture_whose_driver_died_still_counts_through_its_own_capture_json(self):
        play = self.root / "captures" / "roms" / A[:12] / "play"
        play.mkdir(parents=True)
        (play / "video.mp4").write_bytes(b"")
        (play / "capture.json").write_text(json.dumps({"first_non_black_field": 12, "frames_captured": 600}))
        got = library.scan_reel(self.root, {A[:12]: A[:12]}, [self.root / "captures"])[A[:12]]
        self.assertEqual((got.source, got.first_field, got.frames), ("captures", 12, 600))
        self.assertEqual(library.captured_ids(self.root / "captures"), {A[:12]})

    def test_a_capture_still_running_has_no_capture_json_and_is_not_done(self):
        play = self.root / "captures" / "roms" / A[:12] / "play"
        play.mkdir(parents=True)
        (play / "video.silent.mp4").write_bytes(b"")
        self.assertEqual(library.captured_ids(self.root / "captures"), set())
        self.assertEqual(library.scan_reel(self.root, {A[:12]: A[:12]}, [self.root / "captures"]), {})

    def test_reel_ignores_roms_the_ledger_does_not_know(self):
        self.reel_record("full-x", "d" * 12, 7, 100)
        self.assertEqual(library.scan_reel(self.root, {A[:12]: A[:12]}), {})

    def test_stage_d_takes_all_snapshots_from_the_first_root_that_has_any(self):
        for run, fields in (("new", (1800,)), ("old", (1800, 3600))):
            driven = self.root / run / "per" / A[:12] / "runs" / A[:12] / "driven"
            driven.mkdir(parents=True)
            for f in fields:
                (driven / f"snap-{f:05d}.png").write_bytes(b"")
        got = library.scan_stage_d([library.stage_d_root(self.root / "new"), library.stage_d_root(self.root / "old")], {A[:12]: A[:12]})
        self.assertEqual((got[A[:12]][0], [f for f, _ in got[A[:12]][1]]), ("new", [1800]))

    def night(self, date, status, sha, roms=()):
        night = self.root / "nightly" / date
        (night / "stage-d" / "runs").mkdir(parents=True)
        (night / "state.json").write_text(json.dumps({"sha": sha, "jobs": {"stage-d": {"status": status}}}))
        for rom in roms:
            driven = night / "stage-d" / "runs" / rom / "driven"
            driven.mkdir(parents=True)
            (driven / "snap-01800.png").write_bytes(b"")

    def test_finished_nightly_stage_d_runs_come_first_newest_first_and_name_their_commit(self):
        new, old = "1" * 40, "2" * 40
        self.night("2026-12-16", "done", new, [A[:12]])
        self.night("2026-12-15", "done", old, [A[:12], B[:12]])
        self.night("2026-12-17", "running", "3" * 40, [A[:12], B[:12]])
        (self.root / "nightly" / "selftest-2").mkdir()
        roots = library.nightly_stage_d_roots(self.root / "nightly")
        self.assertEqual([r.name for r in roots], ["nightly-2026-12-16-" + new[:12], "nightly-2026-12-15-" + old[:12]])
        wave2 = self.root / "stageD-abcdef12" / "per" / B[:12] / "runs" / B[:12] / "driven"
        wave2.mkdir(parents=True)
        (wave2 / "snap-03600.png").write_bytes(b"")
        got = library.scan_stage_d([*roots, library.stage_d_root(self.root / "stageD-abcdef12")], {A[:12]: A[:12], B[:12]: B[:12]})
        self.assertEqual({k: v[0] for k, v in got.items()}, {A[:12]: roots[0].name, B[:12]: roots[1].name})
        self.assertEqual(library.stage_d_sha(got[A[:12]][0]), new[:12])
        self.assertEqual(library.shots_for(None, got[A[:12]])[0][-1].fn64_sha, new[:12])

    def test_a_night_with_no_commit_is_refused_loudly(self):
        self.night("2026-12-16", "done", "main")
        with self.assertRaisesRegex(ValueError, "no fn64 commit"):
            library.nightly_stage_d_roots(self.root / "nightly")


class FlagTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.flags = library.FlagStore(Path(self.tmp.name) / "reel" / "flags.jsonl")
        self.known = {A, B}

    def record(self, **payload):
        return self.flags.record(self.known, {"rom": A, **payload}, {"d_tier": "D1"})

    def test_set_then_clear_leaves_no_flag_and_both_events_stay_in_the_file(self):
        self.record(tags=["garbage"], note=" odd ")
        self.assertEqual(self.flags.current()[A]["note"], "odd")
        self.record(action="clear")
        self.assertEqual(self.flags.current(), {})
        self.assertEqual(len(self.flags.path.read_text().splitlines()), 2)

    def test_latest_event_wins_and_tags_are_sorted_and_deduplicated(self):
        self.record(tags=["frozen"])
        self.record(tags=["title-ok", "frozen", "frozen"])
        self.assertEqual(self.flags.current()[A]["tags"], ["frozen", "title-ok"])

    def test_the_event_carries_the_context_the_labeller_saw(self):
        self.assertEqual(self.record()["context"], {"d_tier": "D1"})

    def test_the_file_and_its_directory_are_private(self):
        self.record()
        self.assertEqual(stat.S_IMODE(self.flags.path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.flags.path.parent.stat().st_mode), 0o700)

    def test_bad_input_is_refused_and_writes_nothing(self):
        for payload in ({"rom": "d" * 64}, {"tags": ["lovely"]}, {"tags": "garbage"}, {"note": "x" * 2001}, {"action": "delete"}):
            with self.assertRaises(library.FlagError, msg=str(payload)):
                self.flags.record(self.known, {"rom": A, **payload}, {})
        self.assertFalse(self.flags.path.exists())


def synthetic_ledger(root: Path) -> tuple[Path, Path]:
    """A ledger holding one passing and one refused ROM (plus a byte-order twin of the first)."""
    import store

    ldir, index = root / "ledger", root / "index.json"
    conn = store.connect(ldir)

    def run(kind, results):
        r = store.Run(None, "unknown", kind, "main", kind, kind, kind + "-digest", "2026-01-01T00:00:00+00:00",
                      started_at="2026-01-01T00:00:00+00:00")
        with store.write_txn(conn):
            store.insert_run(conn, r, results)

    run("aot-gate", [store.Result(A, stage_a="pass"), store.Result(B, stage_a="refuse", signature="refuse:2 destinations")])
    run("sweep-60f", [store.Result(A, rc=0, vi_irqs=5, gfx_tasks=3, non_uniform=True),
                      store.Result(B, rc=0, vi_irqs=0, gfx_tasks=0, non_uniform=False, signature="stall:pi-no-rsp-task")])
    # C and NU are read at the canonical 600-field horizon (docs/CORPUS-LEDGER.md).
    run("census-600f", [store.Result(A, rc=0, vi_irqs=600, gfx_tasks=30, non_uniform=True),
                        store.Result(B, rc=0, vi_irqs=0, gfx_tasks=0, non_uniform=False, signature="stall:pi-no-rsp-task")])
    run("stage-d", [store.Result(A, d_tier="D1", d_blocker="late_input_ignored", signature="stage-d:late_input_ignored")])
    store.add_aliases(conn, {TWIN: A}, {A, B, TWIN}, "test", "2026-01-01T00:00:00+00:00")
    conn.close()
    index.write_text(json.dumps({"entries": [
        {"sha256": A, "path": "/x/First Title (USA).z64"}, {"sha256": TWIN, "path": "/x/First Title (USA).v64"},
        {"sha256": B, "path": "/x/Second Title (USA).z64"}]}))
    return ldir, index


class LedgerReadTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.ldir, self.index = synthetic_ledger(Path(self.tmp.name))

    def test_one_row_per_distinct_rom_with_stage_badges_and_blocker(self):
        table = library.rom_table(self.ldir, self.index)
        rows = {r.key: r for r in table.rows}
        self.assertEqual(set(rows), {A, B})
        self.assertEqual(rows[A].stages, {"A": True, "B": True, "C": True, "NU": True})
        self.assertEqual(rows[A].d_tier, "D1")
        self.assertEqual(rows[A].blocker, "stage-d:late_input_ignored")
        self.assertEqual(rows[B].stages, {"A": False, "B": False, "C": False, "NU": False})
        self.assertEqual((rows[B].d_tier, rows[B].blocker), (None, "stall:pi-no-rsp-task"))
        self.assertEqual(rows[A].title, "First Title (USA)")

    def test_twin_prefixes_resolve_to_the_rom_row(self):
        ids = library.rom_table(self.ldir, self.index).ids
        self.assertEqual((ids[A[:12]], ids[TWIN[:12]], ids[B[:12]]), (A[:12], A[:12], B[:12]))

    def test_reading_never_modifies_the_ledger(self):
        db = self.ldir / "ledger.sqlite"
        before = db.read_bytes()
        library.rom_table(self.ldir, self.index)
        self.assertEqual(db.read_bytes(), before)


class BlockerTests(unittest.TestCase):
    def cell(self, signature=None, refusal=None):
        return {"signature": signature, "refusal": refusal}

    def test_runtime_failure_beats_stage_d_blocker_beats_stage_a_refusal(self):
        self.assertEqual(library.blocker_of(self.cell("stall:x", "refuse:y"), "late"), "stall:x")
        self.assertEqual(library.blocker_of(self.cell(None, "refuse:y"), "late"), "late")
        self.assertEqual(library.blocker_of(self.cell(None, "refuse:y"), None), "refuse:y")
        self.assertIsNone(library.blocker_of(self.cell(), None))


def entry(key=A, frames=(), first=None, steady=None, state=None, b=True, d_tier=None):
    refs = [library.FrameRef(n, f"label {n}", f"thumbs/{key[:12]}/{n}.jpg", "src") for n in frames]
    return library.LibraryEntry(key, key[:12], "T", {"A": True, "B": b, "C": None, "NU": None}, d_tier, None,
                                state or library.frame_state(refs, False), first, steady, refs)


class LibraryTests(unittest.TestCase):
    def test_frame_state(self):
        ref = library.FrameRef("d-0030", "l", "p", "s")
        self.assertEqual(library.frame_state([], False), "none")
        self.assertEqual(library.frame_state([], True), "blank")
        self.assertEqual(library.frame_state([ref], True), "frame")

    def test_the_index_round_trips_and_names_its_schema(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            entries = [entry(frames=("r-first", "d-0030"), first="r-first", steady="d-0030", d_tier="D1"), entry(B, state="blank")]
            library.write_library(root, entries)
            self.assertEqual(json.loads((root / "library.json").read_text())["schema"], library.LIBRARY_SCHEMA)
            self.assertEqual(library.read_library(root), entries)
            self.assertEqual(stat.S_IMODE((root / "library.json").stat().st_mode), 0o600)
            self.assertEqual(entries[0].frame("d-0030").path, "thumbs/aaaaaaaaaaaa/d-0030.jpg")
            self.assertIsNone(entries[0].frame("r-0005"))

    def test_an_index_with_another_schema_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "library.json").write_text(json.dumps({"schema": "other", "roms": []}))
            with self.assertRaises(SystemExit):
                library.read_library(Path(tmp))

    def test_flags_join_by_key_and_leave_unflagged_roms_none(self):
        flag = {"tags": ["frozen"], "note": "n", "ts": "t", "rom": A}
        tiles = library.with_flags([entry(), entry(B)], {A: flag})
        self.assertEqual([t["flag"] for t in tiles], [{"tags": ["frozen"], "note": "n", "ts": "t"}, None])
        self.assertEqual(tiles[0]["frames"], [])


class MissingCaptureTests(unittest.TestCase):
    def test_only_live_vi_roms_with_no_capture_and_not_yet_done_are_selected(self):
        entries = [entry("1" * 64), entry("2" * 64, b=False), entry("3" * 64, frames=("d-0030",)),
                   entry("4" * 64, state="blank"), entry("5" * 64, b=None)]
        self.assertEqual([e.id for e in library.missing_captures(entries, set())], ["1" * 12])
        self.assertEqual(library.missing_captures(entries, {"1" * 12}), [])

    def test_refresh_retakes_live_vi_roms_without_a_usable_frame_not_yet_captured_at_the_commit(self):
        keys = {n: n * 64 for n in "123456"}
        entries = [entry(keys["1"], state="none"), entry(keys["2"], state="blank"), entry(keys["3"], frames=("d-0030",)),
                   entry(keys["4"], state="none", b=False), entry(keys["5"], state="blank"), entry(keys["6"], state="none")]
        with tempfile.TemporaryDirectory() as tmp:
            captures = Path(tmp)
            for n, commit, mtime in (("2", "c" * 40, 100), ("5", "d" * 40, 200), ("6", "d" * 40, 50)):
                play = captures / "roms" / (n * 12) / "play"
                play.mkdir(parents=True)
                (play / "record.json").write_text(json.dumps({"capture": {}, "fn64_commit": commit}))
                os.utime(play / "record.json", (mtime, mtime))
            records = library.capture_records(captures)
        self.assertEqual(records["6" * 12], ("d" * 40, 50))
        got = [e.id[0] for e in library.refresh_captures(entries, records, "d" * 40)]
        self.assertEqual(got, ["1", "2"])
        self.assertEqual([e.id[0] for e in library.refresh_captures(entries, records, "e" * 40)], ["1", "6", "2", "5"])

    def test_refresh_also_retakes_a_framed_rom_whose_render_flag_came_from_an_older_binary(self):
        flagged = entry("1" * 64, frames=("d-0030",))
        flagged = library.LibraryEntry(**{**flagged.__dict__, "auto_flags": [{"flag": "bottom_half_blank", "frame": "d-0030", "score": 1.0, "note": "n"}]})
        other = library.LibraryEntry(**{**entry("2" * 64, frames=("d-0030",)).__dict__, "auto_flags": [{"flag": "frozen_note", "frame": "d-0030", "score": 1.0, "note": "n"}]})
        clean = entry("3" * 64, frames=("d-0030",))
        records = {"1" * 12: ("c" * 40, 10.0)}
        self.assertEqual([e.id[0] for e in library.refresh_captures([flagged, other, clean], records, "d" * 40)], ["1"])
        self.assertEqual(library.refresh_captures([flagged, other, clean], records, "c" * 40), [], "already captured at this commit")
        for flag in library.RENDER_FLAGS:
            with self.subTest(flag):
                e = library.LibraryEntry(**{**flagged.__dict__, "auto_flags": [{"flag": flag, "frame": "d-0030", "score": 1.0, "note": "n"}]})
                self.assertEqual(len(library.refresh_captures([e], {}, "d" * 40)), 1)


class BuildTests(unittest.TestCase):
    def table(self):
        return library.RomTable([library.RomRow(A, "T", {"A": True, "B": True, "C": None, "NU": None}, "D1", "why")], {}, {})

    def test_pal_frame_ref_keeps_field_and_does_not_reuse_a_legacy_thumbnail(self):
        def extract(_ffmpeg, _shot, dst):
            dst.write_bytes(b"new")
            return True

        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(library, "extract", side_effect=extract):
            root = Path(tmp)
            old = root / "thumbs" / A[:12] / "r-first.jpg"
            old.parent.mkdir(parents=True)
            old.write_bytes(b"old")
            reel = library.ReelRun("full-x", Path("v.mp4"), 92, 1400, 1.0, fps=50)
            got, = library.build_entries(self.table(), {A[:12]: reel}, {}, root, "ffmpeg")
            first = got.frames[0]
            self.assertEqual((first.field, first.fps), (92, 50))
            self.assertEqual((root / first.path).read_bytes(), b"new")
            self.assertEqual(old.read_bytes(), b"old")

    def test_extraction_failures_leave_no_frame_and_no_partial_file(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(library, "extract", return_value=False):
            got, = library.build_entries(self.table(), {}, {A[:12]: snaps(1800)}, Path(tmp), "ffmpeg", log=lambda *_: None)
            self.assertEqual((got.frames, got.frame_state, got.steady), ([], "none", None))
            self.assertEqual(list(Path(tmp).rglob("*.jpg")), [])

    def test_existing_frames_are_reused_without_running_ffmpeg_and_paths_are_relative(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "thumbs" / A[:12]).mkdir(parents=True)
            (root / "thumbs" / A[:12] / "d-0030.jpg").write_bytes(b"x")
            with mock.patch.object(library, "extract", side_effect=AssertionError("ran ffmpeg")):
                got, = library.build_entries(self.table(), {}, {A[:12]: snaps(1800)}, root, "ffmpeg")
            self.assertEqual((got.steady, got.frame_state, got.d_tier, got.blocker), ("d-0030", "frame", "D1", "why"))
            self.assertEqual(got.frames[0].path, f"thumbs/{A[:12]}/d-0030.jpg")

    def test_a_black_capture_is_blank_not_missing(self):
        with tempfile.TemporaryDirectory() as tmp:
            got, = library.build_entries(self.table(), {A[:12]: reel_run(first=None)}, {}, Path(tmp), "ffmpeg")
            self.assertEqual(got.frame_state, "blank")

    def test_limit_stops_extraction_but_keeps_the_entry(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(library, "extract", return_value=True) as ex:
            got, = library.build_entries(self.table(), {}, {A[:12]: snaps(1800, 3600)}, Path(tmp), "ffmpeg", limit=0)
            ex.assert_not_called()
            self.assertEqual(got.frames, [])

    def test_ffmpeg_seeks_videos_and_converts_snapshots(self):
        video = library.Shot("r-0005", "l", 300, "s", Path("v.mp4"), True)
        snap = library.Shot("d-0030", "l", 1800, "s", Path("s.png"), False)
        self.assertEqual(library.ffmpeg_cmd("ff", video, Path("o.jpg"))[4:8], ["-ss", "5.000", "-i", "v.mp4"])
        self.assertNotIn("-ss", library.ffmpeg_cmd("ff", snap, Path("o.jpg")))
        last = library.Shot("r-last", "l", 540, "s", Path("v.mp4"), True, from_end=True)
        self.assertEqual(library.ffmpeg_cmd("ff", last, Path("o.jpg"))[4:8], ["-sseof", "-0.1", "-i", "v.mp4"])


class StageHistoryTests(unittest.TestCase):
    def state(self, tiers, nus):
        runs = [{"run_id": f"d{i}", "kind": "stage-d"} for i in range(len(tiers))] + [{"run_id": f"n{i}", "kind": "sweep-60f"} for i in range(len(nus))]
        results = {f"d{i}": {A: {"d_tier": t, "d_blocker": None}} for i, t in enumerate(tiers)}
        results.update({f"n{i}": {A: {"nu": v}} for i, v in enumerate(nus)})
        return mock.Mock(main_runs=lambda: runs, results=results)

    def histories(self, tiers, nus):
        with mock.patch.object(library.views, "metric", lambda row, name, kind: row["nu"]):
            return library.stage_histories(self.state(tiers, nus), [A])[A]

    def test_tiers_and_nu_results_are_listed_oldest_first_and_unmeasured_tiers_are_dropped(self):
        self.assertEqual(self.histories(["D0", None, "D1"], [False, True]), {"tiers": ["D0", "D1"], "nu": [False, True]})

    def test_other_roms_are_ignored(self):
        self.assertEqual(library.stage_histories(self.state(["D1"], []), ["f" * 64]), {"f" * 64: {"tiers": [], "nu": []}})


class FamilyFieldTests(unittest.TestCase):
    def table(self, tmp, files):
        """A table of rows named by their one-letter keys, each ROM written to a file under tmp."""
        paths, rows = {}, []
        for key, (name, data) in files.items():
            p = Path(tmp) / name
            p.write_bytes(data)
            paths[key] = str(p)
            rows.append(library.RomRow(key, "T", {"A": True, "B": True, "C": None, "NU": None}, "D1", None))
        return library.RomTable(rows, {k[:12]: k[:12] for k in files}, paths, {k: 1 for k in files})

    def rom(self, code="NXX", country="E", revision=0, size=0x2000, body=b""):
        data = bytearray(size)
        data[0:4] = bytes.fromhex("80371240")
        data[0x3B:0x3E], data[0x3E], data[0x3F] = code.encode(), ord(country), revision
        data[0x40:0x40 + len(body)] = body
        return bytes(data)

    def test_headers_and_roles_land_on_each_key_and_an_unreadable_rom_is_left_out(self):
        with tempfile.TemporaryDirectory() as tmp:
            table = self.table(tmp, {A: ("a.z64", self.rom(body=b"x")), B: ("b [!].z64", self.rom(country="J", body=b"y")), TWIN: ("c.z64", b"junk")})
            logged = []
            got = library.family_fields(table, log=logged.append)
        self.assertEqual(set(got), {A, B})
        self.assertEqual((got[A]["game_code"], got[A]["variant_role"], got[B]["variant_role"], got[B]["variant_of"]), ("NXX", "primary", "region", A))
        self.assertEqual(got[B]["country"], "J")
        self.assertEqual(len(logged), 1)

    def test_a_missing_file_is_left_out_not_fatal(self):
        table = library.RomTable([library.RomRow(A, "T", {}, None, None)], {}, {A: "/nonexistent/x.z64"}, {A: 1})
        self.assertEqual(library.family_fields(table, log=lambda m: None), {})

    def test_entries_take_the_family_fields_and_default_to_a_family_of_one(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "reel"
            table = library.RomTable([library.RomRow(A, "T", {"A": True, "B": None, "C": None, "NU": None}, None, None)], {}, {}, {})
            fam = {A: {"game_code": "NXX", "country": "E", "revision": 1, "rom_size": 8, "variant_role": "modified", "variant_of": B, "variant_note": "n"}}
            with_fam = library.build_entries(table, {}, {}, root, "ffmpeg", family=fam, log=lambda m: None)[0]
            without = library.build_entries(table, {}, {}, root, "ffmpeg", log=lambda m: None)[0]
        self.assertEqual((with_fam.family, with_fam.variant_role, with_fam.variant_of), ("NXX", "modified", B))
        self.assertEqual((without.family, without.variant_role), (A[:12], "primary"))

    def test_the_family_fields_survive_the_index_round_trip_and_older_indexes_read(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            e = entry()
            library.write_library(root, [e.__class__(**{**e.__dict__, "game_code": "NXX", "variant_role": "padded", "variant_of": B})])
            back = library.read_library(root)[0]
            self.assertEqual((back.game_code, back.variant_role, back.variant_of), ("NXX", "padded", B))
            doc = json.loads((root / "library.json").read_text())
            doc["schema"] = "fn64.corpus-library.v1"
            for r in doc["roms"]:
                for k in ("game_code", "country", "revision", "rom_size", "variant_role", "variant_of", "variant_note"):
                    del r[k]
            (root / "library.json").write_text(json.dumps(doc))
            self.assertEqual(library.read_library(root)[0].variant_role, "primary")

    def test_the_analysis_fields_survive_the_round_trip_and_a_v3_index_reads_with_them_unset(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            e = entry()
            flags = [{"flag": "static", "frame": "d-0030", "score": 0.2, "note": "n"}]
            library.write_library(root, [e.__class__(**{**e.__dict__, "rep_frame": "d-0030", "rep_reason": "title screen", "title_detected": True,
                                                         "title_frame": "d-0030", "title_score": 0.9, "title_why": "press start", "auto_flags": flags, "header_name": "NAME",
                                                         "title_confidence": "high", "title_candidates": [{"frame": "d-0030", "score": 0.9}],
                                                         "near_duplicates": [["d-0030", "d-0060", 0.1]]})])
            back = library.read_library(root)[0]
            self.assertEqual((back.rep_frame, back.title_detected, back.title_frame, back.auto_flags, back.header_name), ("d-0030", True, "d-0030", flags, "NAME"))
            self.assertEqual((back.title_confidence, back.title_candidates), ("high", [{"frame": "d-0030", "score": 0.9}]))
            self.assertEqual(back.near_duplicates, [["d-0030", "d-0060", 0.1]])
            doc = json.loads((root / "library.json").read_text())
            doc["schema"] = "fn64.corpus-library.v3"
            for r in doc["roms"]:
                for k in ("rep_frame", "rep_reason", "title_detected", "title_frame", "title_score", "title_why", "auto_flags", "header_name", "title_confidence", "title_candidates", "near_duplicates"):
                    del r[k]
            (root / "library.json").write_text(json.dumps(doc))
            old = library.read_library(root)[0]
            self.assertEqual((old.rep_frame, old.title_detected, old.auto_flags, old.title_confidence, old.title_candidates), (None, None, [], None, []))
            self.assertEqual(old.near_duplicates, [])

    def test_the_audio_and_screen_fields_survive_the_round_trip_and_a_v6_index_reads_with_them_unset(self):
        names = ("audio_alive", "audio_class", "audio_detail", "screen_label", "screen_confidence", "screen_labels")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            e = entry()
            library.write_library(root, [e.__class__(**{**e.__dict__, "audio_alive": True, "audio_class": "music", "audio_detail": {"seconds": 9.0},
                                                         "screen_label": "title", "screen_confidence": 90, "screen_labels": {"d-0030": ["title", 90]}})])
            back = library.read_library(root)[0]
            self.assertEqual((back.audio_alive, back.audio_class, back.audio_detail), (True, "music", {"seconds": 9.0}))
            self.assertEqual((back.screen_label, back.screen_confidence, back.screen_labels), ("title", 90, {"d-0030": ["title", 90]}))
            doc = json.loads((root / "library.json").read_text())
            doc["schema"] = "fn64.corpus-library.v6"
            for r in doc["roms"]:
                for k in names:
                    del r[k]
            (root / "library.json").write_text(json.dumps(doc))
            old = library.read_library(root)[0]
            self.assertEqual((old.audio_alive, old.audio_class, old.audio_detail, old.screen_label, old.screen_labels), (None, None, {}, None, {}))

    def test_the_logo_frames_survive_the_round_trip_and_a_v7_index_reads_with_none(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            e = entry()
            logos = [{"frame": "d-0030", "games": 4, "why": "in 4 games; a lone name", "cluster": 0}]
            library.write_library(root, [e.__class__(**{**e.__dict__, "logo_frames": logos})])
            self.assertEqual(library.read_library(root)[0].logo_frames, logos)
            doc = json.loads((root / "library.json").read_text())
            doc["schema"] = "fn64.corpus-library.v7"
            for r in doc["roms"]:
                del r["logo_frames"]
            (root / "library.json").write_text(json.dumps(doc))
            self.assertEqual(library.read_library(root)[0].logo_frames, [])

    def test_the_report_counts_roles_lists_multi_rom_families_and_the_index_entries_folded_together(self):
        with tempfile.TemporaryDirectory() as tmp:
            table = self.table(tmp, {A: ("a.z64", self.rom(body=b"x")), B: ("b.z64", self.rom(body=b"y")), TWIN: ("c.z64", self.rom(code="NZZ"))})
            table = library.RomTable(table.rows, table.ids, table.paths, {A: 2, B: 1, TWIN: 1})
            report = library.family_report(table, library.family_fields(table))
        self.assertEqual((report["roms"], report["families"], report["index_entries"]), (3, 2, 4))
        self.assertEqual(report["roles"], {"modified": 1, "primary": 2})
        self.assertEqual(report["same_rom_in_several_index_entries"], [[A[:12], 2]])
        self.assertEqual(list(report["multi_rom_families"]), ["NXX"])
        self.assertNotIn("normalized_hash_collisions", report)

    def test_the_hash_check_finds_collisions_and_keys_that_are_not_the_normalized_hash(self):
        with tempfile.TemporaryDirectory() as tmp:
            same = self.rom(body=b"x")
            swapped = bytearray(same)
            swapped[0::2], swapped[1::2] = same[1::2], same[0::2]
            table = self.table(tmp, {A: ("a.z64", same), B: ("b.v64", bytes(swapped))})
            hashes = library.normalized_hashes(table)
            report = library.family_report(table, {}, hashes)
        self.assertEqual(hashes[A], hashes[B])
        self.assertEqual(report["normalized_hash_collisions"], [[A[:12], B[:12]]])
        self.assertEqual(report["key_is_not_the_normalized_hash"], [A[:12], B[:12]])


if __name__ == "__main__":
    unittest.main()
