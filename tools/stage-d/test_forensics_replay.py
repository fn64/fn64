"""Unit tests for forensics_replay.py. They start no capture and read no ROM."""

import contextlib
import io
import json
import os
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import forensics_replay as fr  # noqa: E402


SAMPLE = "exc.sample:code=2 epc=80001234 word=deadbeef"


def quietly(argv):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        fr.main(argv)
    return out.getvalue()


class ForensicsReplay(unittest.TestCase):
    def test_the_list_is_bounded_and_names_keys_only(self):
        replays = fr.load_list()
        self.assertEqual(len(replays), 6)
        for replay in replays:
            self.assertLess(replay.fields, 10_800)
        listing = quietly(["list", "--key", replays[0].key])
        self.assertIn(replays[0].key, listing)
        self.assertNotIn(replays[1].key, listing)
        with self.assertRaises(SystemExit):
            fr.choose(replays, ["0" * 12])

    def test_run_needs_the_window(self):
        with mock.patch.object(fr.subprocess, "run") as spawned, self.assertRaisesRegex(SystemExit, "window"):
            fr.main(["run", "--index", "/nonexistent", "--out", "/nonexistent"])
        spawned.assert_not_called()

    def test_a_capture_gets_the_rows_switches_and_no_stray_knob(self):
        replay = fr.load_list()[0]
        env = fr.environment(replay, {"PATH": "/bin", "FN64_WATCH_WRITE": "x", "FN64_RUN_SLOT_CLI": "cli"},
                             Path("/private/snapshots"))
        self.assertEqual(env, {
            "PATH": "/bin", "FN64_RUN_SLOT_CLI": "cli", "FN64_EXC_RAM_WATCH": "0x0..0x800000",
            "FN64_EXC_VECTOR_WATCH": "1", "FN64_EXC_STORM_CUTOFF": "1",
            "FN64_EXC_SNAPSHOTS": "/private/snapshots"})
        cmd = fr.command(replay, Path("bin"), Path("rom"), Path("out"), 9, None)
        self.assertEqual(float(cmd[cmd.index("--seconds") + 1]) * 60, replay.fields)
        self.assertIn("--diag-census", cmd)

    def test_a_declared_save_row_needs_its_manifest(self):
        replay = next(r for r in fr.load_list() if r.declared_save)
        with self.assertRaisesRegex(SystemExit, "declared save"):
            fr.command(replay, Path("bin"), Path("rom"), Path("out"), 9, None)
        self.assertIn("--save-manifest", fr.command(replay, Path("b"), Path("r"), Path("o"), 9, Path("m")))

    def test_the_index_must_name_a_key_exactly_once(self):
        replays = fr.load_list()[:1]
        entry = {"sha256": replays[0].key + "0" * 52, "path": "/rom"}
        with tempfile.TemporaryDirectory() as tmp:
            index = Path(tmp) / "index.json"
            index.write_text(json.dumps({"entries": [entry]}))
            self.assertEqual(fr.rom_paths(index, replays), {replays[0].key: Path("/rom")})
            for entries in ([], [entry, entry]):
                index.write_text(json.dumps({"entries": entries}))
                with self.assertRaisesRegex(SystemExit, "expected 1"):
                    fr.rom_paths(index, replays)

    def saved(self, tmp, replay, frames, theirs, forensics=...):
        """A replay record and one saved capture; returns the report command."""
        sha = replay.key + "0" * 52
        out, saved = Path(tmp) / "out" / replay.key, Path(tmp) / "saved" / "rom-0001" / "driven"
        fr.private_dir(fr.private_dir(out.parent) / out.name)
        saved.mkdir(parents=True)
        run = {"schema": fr.stage_d.RUN_SCHEMA, "vi_fields": len(frames), "crash": None, "rom_sha256": sha, "trace": {"frame": frames}}
        if forensics is ...:
            forensics = {"ram_writes": {"total": 7}, "storm": None}
        census = {"entries": [{"id": SAMPLE}, {"id": "exc:2"}], "exception_forensics": forensics}
        (out / "run.json").write_text(json.dumps(run))
        (out / "diag-census.json").write_text(json.dumps(census))
        (saved / "run.json").write_text(json.dumps({**run, "trace": {"frame": theirs}}))
        return ["report", "--out", str(out.parent), "--key", replay.key, "--baseline", str(saved.parents[1])]

    def test_report_prints_a_summary_and_keeps_samples_in_a_private_file(self):
        replay = fr.load_list()[0]
        with tempfile.TemporaryDirectory() as tmp:
            argv = self.saved(tmp, replay, ["a", "b"], ["a", "b"])
            text = quietly(argv)
            self.assertIn("1 samples", text)
            for captured in ("deadbeef", "exc.sample", "80001234"):
                self.assertNotIn(captured, text)
            samples = Path(tmp) / "out" / replay.key / "samples.txt"
            self.assertEqual(samples.read_text(), SAMPLE + "\n")
            self.assertEqual(samples.stat().st_mode & 0o777, 0o600)

    def test_no_output_goes_through_a_link(self):
        replay = fr.load_list()[0]
        with tempfile.TemporaryDirectory() as tmp:
            argv = self.saved(tmp, replay, ["a"], ["a"])
            marker = Path(tmp) / "marker"
            marker.write_text("kept")
            samples = Path(tmp) / "out" / replay.key / "samples.txt"
            samples.symlink_to(marker)
            quietly(argv)
            self.assertEqual(marker.read_text(), "kept")
            self.assertFalse(samples.is_symlink())
            self.assertEqual(samples.read_text(), SAMPLE + "\n")
            self.assertEqual(samples.stat().st_mode & 0o777, 0o600)
            quietly(argv)  # a second report replaces its own file
            row = samples.parent
            row.chmod(0o755)
            with self.assertRaisesRegex(SystemExit, "chmod 700"):
                quietly(argv)
            row.chmod(0o700)
            row.rename(Path(tmp) / "elsewhere")
            row.symlink_to(Path(tmp) / "elsewhere")
            with self.assertRaisesRegex(SystemExit, "is a link"):
                quietly(argv)

    def test_a_replay_starts_in_an_empty_folder(self):
        replay = fr.load_list()[0]
        with tempfile.TemporaryDirectory() as tmp:
            index = Path(tmp) / "index.json"
            index.write_text(json.dumps({"entries": [{"sha256": replay.key + "0" * 52, "path": "/rom"}]}))
            row = fr.private_dir(fr.private_dir(Path(tmp) / "out") / replay.key)
            (row / "stderr.log").symlink_to(index)
            before = index.read_text()
            with mock.patch.object(fr.subprocess, "run") as spawned, \
                    mock.patch.object(fr.stage_d, "run_slot_prefix", return_value=[]), \
                    self.assertRaisesRegex(SystemExit, "unfinished replay"):
                quietly(["run", "--index", str(index), "--out", str(row.parent), "--key", replay.key,
                         "--window-granted"])
            spawned.assert_not_called()
            self.assertEqual(index.read_text(), before)

    def test_report_needs_an_armed_record(self):
        with tempfile.TemporaryDirectory() as tmp:
            argv = self.saved(tmp, fr.load_list()[0], ["a"], ["a"], forensics=None)
            with self.assertRaisesRegex(SystemExit, "not armed"):
                quietly(argv)

    def test_a_baseline_only_vouches_for_the_fields_it_covers(self):
        replay = fr.load_list()[0]
        full = [str(i) for i in range(replay.fields)]
        for frames, theirs, verdict in (
            (full, full + ["later"], f"identical over all {replay.fields} fields"),
            (full, full[:2] + ["x"] + full[3:], "DIFFER from field 2"),
            (full, full[:3], f"INCOMPLETE: 3 of {replay.fields} fields compared, identical so far"),
            (full[:3], full, f"INCOMPLETE: 3 of {replay.fields} fields compared, identical so far"),
            ([], full, f"INCOMPLETE: 0 of {replay.fields} fields compared"),
            (full, [], f"INCOMPLETE: 0 of {replay.fields} fields compared"),
            ([""] * replay.fields, [""] * replay.fields, "no frame was ever presented"),
            (["a"] * replay.fields, ["a"] * replay.fields, "weak: 1 distinct frame"),
        ):
            with self.subTest(verdict), tempfile.TemporaryDirectory() as tmp:
                text = quietly(self.saved(tmp, replay, frames, theirs))
                self.assertIn(verdict, text)
                self.assertEqual("identical over all" in text, not verdict.startswith(("DIFFER", "INCOMPLETE")), text)
        with tempfile.TemporaryDirectory() as tmp:
            argv = self.saved(tmp, replay, full, full)
            self.assertIn("none saved", quietly(argv[:-1] + [str(Path(tmp) / "elsewhere")]))

    def test_outputs_stay_private_and_outside_every_checkout(self):
        with tempfile.TemporaryDirectory() as tmp:
            checkout = Path(tmp) / "checkout"
            (checkout / "deep").mkdir(parents=True)
            (checkout / ".git").write_text("gitdir: elsewhere")
            shared = Path(tmp) / "shared"
            shared.mkdir(mode=0o700)
            shared.chmod(0o755)
            for out, reason in ((checkout / "deep" / "new", "inside a git checkout"), (fr.HERE / "out", "inside a git"),
                                (shared, "chmod 700")):
                for command in (["run", "--index", "/nonexistent", "--window-granted"], ["report"]):
                    with self.subTest(out=out, command=command[0]), self.assertRaisesRegex(SystemExit, reason):
                        quietly(command + ["--out", str(out)])
                self.assertFalse((checkout / "deep" / "new").exists())
            fresh = Path(tmp) / "a" / "b"
            fr.private_dir(fresh)
            self.assertEqual(fresh.stat().st_mode & 0o777, 0o700)

    def test_a_replay_writes_files_only_its_owner_can_read(self):
        replay = fr.load_list()[0]
        with tempfile.TemporaryDirectory() as tmp:
            index = Path(tmp) / "index.json"
            index.write_text(json.dumps({"entries": [{"sha256": replay.key + "0" * 52, "path": "/rom"}]}))
            out = Path(tmp) / "out"
            made = []

            def capture(cmd, **kwargs):
                probe = out / replay.key / "probe"
                probe.write_text("x")
                made.append(probe.stat().st_mode & 0o777)
                return mock.Mock(returncode=0)

            before = os.umask(0o022)
            try:
                with mock.patch.object(fr.subprocess, "run", capture), \
                        mock.patch.object(fr.stage_d, "run_slot_prefix", return_value=[]):
                    quietly(["run", "--index", str(index), "--out", str(out), "--key", replay.key, "--window-granted"])
                self.assertEqual(os.umask(0o022), 0o022, "the caller's umask is left as it was")
            finally:
                os.umask(before)
            self.assertEqual(made, [0o600])
            self.assertEqual((out / replay.key / "stderr.log").stat().st_mode & 0o777, 0o600)

    def test_the_summary_names_each_snapshot_and_a_missing_end(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            self.assertEqual(fr.snapshot_summary(folder), "0 machine snapshots: none; NO END SNAPSHOT")
            for name, kind, field, image in (("001-AdES", "AdES", 7, True), ("002-AdES", "AdES", 9, False)):
                (folder / f"{name}.json").write_text(json.dumps({"kind": kind, "field": field, "rdram_image": image}))
            taken = "AdES at field 7 with RDRAM, AdES at field 9"
            self.assertEqual(fr.snapshot_summary(folder), f"2 machine snapshots: {taken}; NO END SNAPSHOT")
            (folder / "003-end.json").write_text(json.dumps({"kind": "end", "field": 10, "rdram_image": True}))
            self.assertEqual(fr.snapshot_summary(folder),
                             f"3 machine snapshots: {taken}, end at field 10 with RDRAM")

    def test_the_list_holds_no_captured_guest_data(self):
        text = fr.LIST.read_text()
        for replay in fr.load_list():
            text = text.replace(replay.key, "").replace(replay.ram_watch, "")
        self.assertEqual(re.findall(r"\b(?:0x)?[0-9a-fA-F]{6,}\b", text), [])


if __name__ == "__main__":
    unittest.main()
