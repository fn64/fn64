import contextlib
import io
import json
import stat
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import library  # noqa: E402
import pins  # noqa: E402

A, B = "a" * 64, "b" * 64  # synthetic keys, not ROM hashes
GOOD = {"rom_sha12": A[:12], "capture": "run-1", "frame": "d-0030", "field": 1800, "x": 0.25, "y": 0.5}
NOTE = {"text": "hello"}
PAYLOADS = {
    "press": {"button": "Start", "after_s": 2.5, "when_screen_shows": True},
    "expect": {"text": "PRESS START", "region": {"x0": 0.1, "y0": 0.1, "x1": 0.5, "y1": 0.4}, "crop": None},
    "visual_bug": {"category": "wrong-colour", "severity": "high", "note": ""},
    "note": NOTE,
}


class PinParsing(unittest.TestCase):
    def pin(self, kind="note", **over):
        base = {**GOOD, "id": "pin-0123abcd", "kind": kind, "payload": PAYLOADS.get(kind, NOTE), "created_at": "t", "status": "open"}
        return pins.Pin.from_dict({**base, **over})

    def test_every_kind_round_trips_through_its_typed_payload(self):
        classes = {"press": pins.PressPayload, "expect": pins.ExpectPayload, "visual_bug": pins.VisualBugPayload, "note": pins.NotePayload}
        for kind, cls in classes.items():
            pin = self.pin(kind)
            self.assertIsInstance(pin.payload, cls)
            self.assertEqual(pins.Pin.from_dict(pin.to_dict()), pin)

    def test_bad_fields_are_rejected(self):
        bad = [
            {"x": 1.5}, {"y": -0.1}, {"x": True}, {"kind": "nope"}, {"status": "done"}, {"id": "pin-xyz"},
            {"rom_sha12": "abc"}, {"frame": "../x"}, {"capture": ""}, {"field": "7"}, {"extra": 1},
        ]
        for over in bad:
            with self.assertRaises(pins.PinError, msg=str(over)):
                self.pin(**over)

    def test_bad_payloads_are_rejected(self):
        cases = [
            ("press", {"button": "X", "after_s": None, "when_screen_shows": False}),
            ("press", {"button": "A", "after_s": -1, "when_screen_shows": False}),
            ("press", {"button": "A", "after_s": 99999, "when_screen_shows": False}),
            ("press", {"button": "A", "after_s": None, "when_screen_shows": "yes"}),
            ("press", {"button": "A", "surprise": 1}),
            ("expect", {"text": "  ", "region": None, "crop": None}),
            ("expect", {"text": "x", "region": {"x0": 0.5, "y0": 0.1, "x1": 0.4, "y1": 0.4}, "crop": None}),
            ("expect", {"text": "x", "region": None, "crop": "pins/crops/pin-00000000.jpg"}),
            ("expect", {"text": "x", "region": PAYLOADS["expect"]["region"], "crop": "../../token"}),
            ("expect", {"text": "x" * (pins.TEXT_LIMIT + 1), "region": None, "crop": None}),
            ("visual_bug", {"category": "other", "severity": "urgent", "note": ""}),
            ("visual_bug", {"category": "misc", "severity": "low", "note": ""}),
            ("note", {"text": ""}),
        ]
        for kind, payload in cases:
            with self.assertRaises(pins.PinError, msg=f"{kind} {payload}"):
                self.pin(kind, payload=payload)

    def test_the_payload_must_match_the_kind(self):
        with self.assertRaises(pins.PinError):
            self.pin("note", payload=PAYLOADS["press"])

    def test_buttons_cover_the_pad_the_c_buttons_and_the_stick(self):
        for name in ("A", "B", "Z", "Start", "L", "R", "D-up", "C-left", "Stick-right"):
            self.assertIn(name, pins.BUTTONS)


class PinStoreTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.path = Path(self.tmp.name) / "reel" / "pins.jsonl"
        self.store = pins.PinStore(self.path)

    def make(self, kind="note"):
        return self.store.create(pins.new_id(), {**GOOD, "kind": kind, "payload": PAYLOADS[kind]})

    def test_create_update_delete_fold_into_the_current_pins(self):
        pin = self.make()
        self.assertEqual(self.store.current(), {pin.id: pin})
        updated = self.store.update(pin.id, {"status": "routed", "payload": {"text": "changed"}, "x": 0.9})
        self.assertEqual((updated.status, updated.payload.text, updated.x), ("routed", "changed", 0.9))
        self.assertEqual(self.store.current()[pin.id], updated)
        self.store.delete(pin.id)
        self.assertEqual(self.store.current(), {})
        self.assertEqual([json.loads(l)["op"] for l in self.path.read_text().splitlines()], ["create", "update", "delete"])

    def test_the_log_is_append_only(self):
        pin = self.make()
        first = self.path.read_text()
        self.store.update(pin.id, {"status": "resolved"})
        self.store.delete(pin.id)
        self.assertTrue(self.path.read_text().startswith(first))

    def test_the_log_is_private(self):
        self.make()
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.path.parent.stat().st_mode), 0o700)

    def test_kind_frame_and_rom_never_change(self):
        pin = self.make()
        for changes in ({"kind": "press"}, {"frame": "d-0060"}, {"rom_sha12": "c" * 12}, {"status": "bogus"}, {}):
            with self.assertRaises(pins.PinError, msg=str(changes)):
                self.store.update(pin.id, changes)
        self.assertEqual(self.store.current()[pin.id], pin)

    def test_unknown_pins_cannot_be_updated_or_deleted(self):
        with self.assertRaises(pins.PinError):
            self.store.update("pin-00000000", {"status": "routed"})
        with self.assertRaises(pins.PinError):
            self.store.delete("pin-00000000")

    def test_a_corrupt_log_fails_loudly(self):
        self.make()
        with self.path.open("a") as f:
            f.write(json.dumps({"schema": pins.PIN_SCHEMA, "op": "delete", "id": "pin-ffffffff"}) + "\n")
        with self.assertRaises(pins.PinError):
            self.store.current()

    def test_a_create_that_fails_validation_writes_nothing(self):
        with self.assertRaises(pins.PinError):
            self.store.create(pins.new_id(), {**GOOD, "kind": "note", "payload": {"text": ""}})
        self.assertFalse(self.path.exists())


class ExportTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = library.store.private_dir(Path(self.tmp.name) / "reel")
        ref = library.FrameRef("d-0030", "stage D 30 s", f"thumbs/{A[:12]}/d-0030.jpg", "stageD-65f02dfb", 1800, "65f02dfb")
        library.write_library(self.root, [library.LibraryEntry(
            A, A[:12], "Secret Title", {"A": True, "B": True, "C": True, "NU": True}, "D1", "late", "frame", None, "d-0030", [ref])])
        self.store = pins.PinStore(self.root / "pins.jsonl")
        mk = lambda kind, **o: self.store.create(pins.new_id(), {**GOOD, "kind": kind, "payload": PAYLOADS[kind], **o})
        self.bug = mk("visual_bug")
        self.note = mk("note")
        self.routed = mk("visual_bug")
        self.store.update(self.routed.id, {"status": "routed"})

    def export(self, **kw):
        return pins.export_queue(list(self.store.current().values()), library.read_library(self.root), self.root, **kw)

    def test_filters_by_kind_and_status(self):
        ids = lambda q: [i["pin"] for i in q["items"]]
        self.assertEqual(sorted(ids(self.export(kind=None, status=None))), sorted([self.bug.id, self.note.id, self.routed.id]))
        self.assertEqual(ids(self.export(kind="visual_bug", status="open")), [self.bug.id])
        self.assertEqual(ids(self.export(kind="visual_bug", status="routed")), [self.routed.id])
        self.assertEqual(ids(self.export(kind="press", status=None)), [])

    def test_items_carry_what_a_triager_starts_from_and_never_the_title(self):
        queue = self.export(kind="visual_bug", status="open")
        item = queue["items"][0]
        self.assertEqual(queue["schema"], pins.QUEUE_SCHEMA)
        self.assertEqual((item["rom_sha12"], item["rom_key"], item["d_tier"], item["blocker"], item["fn64_sha"], item["field"]),
                         (A[:12], A, "D1", "late", "65f02dfb", 1800))
        self.assertEqual(item["frame_path"], str(self.root / "thumbs" / A[:12] / "d-0030.jpg"))
        self.assertEqual(item["payload"]["category"], "wrong-colour")
        self.assertNotIn("Secret Title", json.dumps(queue))

    def test_cli_writes_a_private_queue_file_at_the_default_path(self):
        with contextlib.redirect_stdout(io.StringIO()):
            code = pins.main(["export", "--root", str(self.root), "--kind", "visual_bug", "--status", "open"])
        self.assertEqual(code, 0)
        out = self.root / "triage" / "pins-visual_bug-open.json"
        self.assertEqual(len(json.loads(out.read_text())["items"]), 1)
        self.assertEqual(stat.S_IMODE(out.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(out.parent.stat().st_mode), 0o700)


class CropCommand(unittest.TestCase):
    def test_the_crop_filter_uses_the_normalized_region(self):
        cmd = pins.crop_cmd("ffmpeg", Path("in.jpg"), pins.Region(0.1, 0.2, 0.5, 0.6), Path("out.jpg"))
        self.assertIn("crop=iw*0.40000:ih*0.40000:iw*0.10000:ih*0.20000", cmd)

    def test_a_failed_crop_leaves_no_file_and_raises(self):
        with tempfile.TemporaryDirectory() as d:
            fake = Path(d) / "ffmpeg"
            fake.write_text("#!/bin/sh\nexit 1\n")
            fake.chmod(0o755)
            dst = Path(d) / "out" / "c.jpg"
            with self.assertRaises(pins.PinError):
                pins.make_crop(str(fake), Path(d) / "in.jpg", pins.Region(0, 0, 1, 1), dst)
            self.assertEqual(list(dst.parent.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
