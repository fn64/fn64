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
        got = library.scan_stage_d([self.root / "new", self.root / "old"], {A[:12]: A[:12]})
        self.assertEqual((got[A[:12]][0], [f for f, _ in got[A[:12]][1]]), ("new", [1800]))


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


class BuildTests(unittest.TestCase):
    def table(self):
        return library.RomTable([library.RomRow(A, "T", {"A": True, "B": True, "C": None, "NU": None}, "D1", "why")], {}, {})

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
        video = library.Shot("r-0005", "l", 5.0, "s", Path("v.mp4"), True)
        snap = library.Shot("d-0030", "l", 30.0, "s", Path("s.png"), False)
        self.assertEqual(library.ffmpeg_cmd("ff", video, Path("o.jpg"))[4:8], ["-ss", "5.000", "-i", "v.mp4"])
        self.assertNotIn("-ss", library.ffmpeg_cmd("ff", snap, Path("o.jpg")))
        last = library.Shot("r-last", "l", 9.0, "s", Path("v.mp4"), True, from_end=True)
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


if __name__ == "__main__":
    unittest.main()
