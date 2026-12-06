#!/usr/bin/env python3
"""ROM-free tests for selecting the same guest scene before grading the pixels."""

import importlib.util
import json
import plistlib
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "capture", Path(__file__).with_name("capture-wm2000-widescreen.py"))
capture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(capture)


class MatchSelection(unittest.TestCase):
    def test_requires_read_swap_bank_camera_and_vertex_identity(self):
        original = dict(tag="1282-1382-3456", read=1282, swaps=1382, origin=0x38fbc0,
                        following_128_bytes="ab" * 32,
                        task_geometry=[None, dict(direct_vtx_loads=131, direct_vtx_sha="12" * 32)])
        wide = dict(original, tag="1282-1382-3406")
        wrong = [dict(wide, **change) for change in (
            {"read": 1283}, {"swaps": 1383}, {"origin": 0x3c7fc0}, {"following_128_bytes": "cd" * 32},
            {"task_geometry": [dict(direct_vtx_loads=131, direct_vtx_sha="34" * 32)]},
            {"task_geometry": original["task_geometry"] + [dict(direct_vtx_loads=4, direct_vtx_sha="56" * 32)]},
        )]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for directory in ("4x3", "16x9"):
                (root / directory).mkdir()
            (root / "4x3/fields.jsonl").write_text(json.dumps(original) + "\n")
            path = root / "16x9/fields.jsonl"
            path.write_text("".join(json.dumps(row) + "\n" for row in wrong))
            with self.assertRaisesRegex(ValueError, "no same-read"):
                capture.select_pair(root)
            with path.open("a") as stream:
                stream.write(json.dumps(wide) + "\n")
            pair = capture.select_pair(root)
            self.assertEqual(pair["old"], dict(original, mode="4x3"))
            self.assertEqual(pair["new"], dict(wide, mode="16x9"))

    def test_baseline_requires_its_pose_on_each_side_without_selecting_by_rendered_results(self):
        reference = dict(read=1261, swaps=1327, origin=0x38fbc0, following_128_bytes="ab" * 32,
                         task_geometry=[dict(direct_vtx_loads=131, direct_vtx_sha="34" * 32)])
        baseline = {"old": dict(reference, mode="4x3", tag="reference-old", matrix=[0]),
                    "new": dict(reference, origin=0x3c7fc0, mode="16x9", tag="reference-wide", matrix=[1])}
        earlier = dict(reference, tag="earlier", read=1260, swaps=1326)
        original = dict(reference, tag="candidate-old", matrix=[2])
        wide = dict(reference, origin=0x3c7fc0, tag="candidate-wide", matrix=[3])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for mode in ("4x3", "16x9"):
                (root / mode).mkdir()
            (root / "4x3/fields.jsonl").write_text("\n".join(map(json.dumps, (earlier, original))))
            wide_file = root / "16x9/fields.jsonl"
            wrong_vertex = dict(wide, task_geometry=wide["task_geometry"] + [
                dict(direct_vtx_loads=1, direct_vtx_sha="56" * 32)])
            wide_file.write_text("\n".join(map(json.dumps, (earlier, original, wrong_vertex))) + "\n")
            with self.assertRaisesRegex(ValueError, "16x9 did not reproduce baseline read 1261"):
                capture.select_pair(root, baseline)
            with wide_file.open("a") as stream:
                stream.write(json.dumps(wide) + "\n")
            selected = capture.select_pair(root, baseline)
            self.assertEqual(selected["old"], dict(original, mode="4x3"))
            self.assertEqual(selected["new"], dict(wide, mode="16x9"))

    def test_prune_keeps_both_graded_native_fields_and_the_first_geometry_image(self):
        with tempfile.TemporaryDirectory() as t:
            root = Path(t)
            selected = {}
            report = {"render_geometry": {"first_complete_fields": {}}}
            for side, mode, enhanced_tag in (("old", "4x3", "1-2-3"), ("new", "16x9", "4-5-6")):
                selected[side] = {"mode": mode, "tag": "1-2-3"}
                report["render_geometry"]["first_complete_fields"][mode] = {"field": enhanced_tag}
                d = root / mode
                d.mkdir()
                for tag in ("1-2-3", "4-5-6", "7-8-9"):
                    for suffix in (".rgba", ".rgba16le"):
                        (d / (tag+suffix)).touch()
                for name in ("geometry.rgba", "geometry.json"):
                    (d / name).touch()
            capture.prune_fields(root, selected, report)
            for mode, tags in (("4x3", ["1-2-3"]), ("16x9", ["1-2-3","4-5-6"])):
                self.assertEqual({p.name for p in (root/mode).iterdir()}, {"geometry.rgba", "geometry.json"}
                                 | {tag+suffix for tag in tags for suffix in (".rgba",".rgba16le")})

    def test_changed_input_is_recorded_and_rejected_after_a_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            executable = root / "game"
            executable.write_bytes(b"before")
            paths = {"shell": executable}
            hashes = {"shell": capture.gate.file_hash(executable)}
            receipt = {"mode": "4x3"}
            capture.record_inputs(root, receipt, paths, hashes, "before")
            executable.write_bytes(b"after")
            with self.assertRaisesRegex(ValueError, "changed after 4x3 run: shell"):
                capture.record_inputs(root, receipt, paths, hashes, "after")
            saved = json.loads((root / "inputs.json").read_text())
            self.assertEqual(saved["before"], hashes)
            self.assertEqual(saved["after"]["shell"], capture.gate.file_hash(executable))

class BundleResolution(unittest.TestCase):
    def test_uses_packaged_runtime_and_named_rom_and_rejects_invalid_bundles(self):
        with tempfile.TemporaryDirectory() as tmp:
            app = Path(tmp) / "Renamed Game.app"
            contents = app / "Contents"
            roms = contents / "Resources/rom"
            roms.mkdir(parents=True)
            (contents / "MacOS").mkdir()
            runtime = contents / "MacOS/GameRuntime"
            runtime.write_bytes(b"old runtime")
            runtime.chmod(0o700)
            name = "Local Title.z64"
            rom = roms / name
            rom.write_bytes(b"synthetic")
            (roms / "other.z64").touch()
            boot = contents / "Resources/boot-context.json"
            boot.write_text("{}")
            info = {"CFBundlePackageType": "APPL", "CFBundleExecutable": "Launch",
                    "CFBundleIdentifier": "org.fn64.game." + capture.gate.NWXE_SHA256, "FN64ROMFile": name}
            plist = contents / "Info.plist"
            plist.write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_BINARY))
            self.assertEqual(capture.bundle_inputs(app),
                             {"shell": runtime.resolve(), "rom": rom.resolve(), "boot_context": boot.resolve()})
            with self.assertRaisesRegex(ValueError, "predates offscreen"):
                capture.require_capture_support(runtime)
            runtime.write_bytes(b"synthetic FN64_WM2000_CAPTURE_DIR runtime")
            capture.require_capture_support(runtime)
            for key, value, message in (
                ("CFBundleIdentifier", "com.example.other", "expected an fn64 game bundle"),
                ("CFBundleExecutable", "Unrelated", "expected an fn64 game bundle"),
                ("FN64ROMFile", "../other.z64", "invalid FN64ROMFile"),
            ):
                with self.subTest(key=key):
                    plist.write_bytes(plistlib.dumps(dict(info, **{key: value})))
                    with self.assertRaisesRegex(ValueError, message):
                        capture.bundle_inputs(app)
            plist.write_bytes(plistlib.dumps(info))
            boot.unlink()
            with self.assertRaises(FileNotFoundError):
                capture.bundle_inputs(app)


if __name__ == "__main__":
    unittest.main()
