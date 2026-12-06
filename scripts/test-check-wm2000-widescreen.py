#!/usr/bin/env python3
"""Content-free regression cases for the native WM2000 widescreen gate."""

import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("wide_gate", Path(__file__).with_name("check-wm2000-widescreen.py"))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


def pattern(wide, zoom=False):
    field = bytearray()
    for y in range(237):
        for x in range(640):
            # Both views sample the same synthetic world at equal vertical scale.
            wx = (x + 0.5) * (854 if wide else 640) / 640 + (0 if wide else 107)
            wy = (y + 0.5) * 480 / 237
            if zoom:
                wx, wy = (wx - 427) * 0.8 + 427, (wy - 240) * 0.8 + 240
            ax, ay = int(wx) // 21, int(wy) // 15
            rgb = ((37 * ax + 17 * ay) % 150, (17 * ax + 7 * ay) % 150, (9 * ax + 41 * ay) % 150)
            if wy > 410:
                rgb = (0, 0, 0)
                if 423 <= wy < 433 and (208 <= wx < 250 or 596 <= wx < 638):
                    rgb = (0, 230, 20)
                if 427 <= wy < 450 and 386 <= wx < 472:
                    rgb = (240, 240, 240)
            field.extend((*rgb, 255))
    return bytes(field)


def source_pixels(field):
    backing = bytearray(480 * 237 * 2)
    for y in range(237):
        for x in range(480):
            r, g, b = gate.sample(field, x, y, 480, 237)
            word = (r >> 3) << 11 | (g >> 3) << 6 | (b >> 3) << 1 | 1
            struct.pack_into("<H", backing, 2 * ((y * 480 + x) ^ 1), word)
    return backing


def digest(value):
    return hashlib.sha256(value).hexdigest()


class NativeCameraGate(unittest.TestCase):
    def test_ring_rope_requires_a_straighter_edge_in_the_same_place(self):
        def pixels(scale, replicate=False, shift=0):
            out = bytearray(116 * 640 * scale * scale * 4)
            for y in range(93 * scale, 116 * scale):
                line = 201 - 0.72 * ((y // scale if replicate else (y + 0.5) / scale) - 103) + shift
                for x in range(181 * scale, 220 * scale):
                    coord = x // scale if replicate else (x + 0.5) / scale
                    if line <= coord < line + 4:
                        out[4 * (y * 640 * scale + x)] = 120
            return out
        native = pixels(1, replicate=True)
        for scale in (2, 4):
            self.assertEqual(len(gate.check_rope(native, pixels(scale), scale)), 3)
            with self.assertRaises(gate.EvidenceError):
                gate.check_rope(native, pixels(scale, replicate=True), scale)
            with self.assertRaisesRegex(gate.EvidenceError, "moved"):
                gate.check_rope(native, pixels(scale, shift=3), scale)

    @classmethod
    def setUpClass(cls):
        cls.original, cls.wide = pattern(False), pattern(True)
        cls.source = [source_pixels(field) for field in (cls.original, cls.wide)]
        def bits(value):
            return struct.unpack(">I", struct.pack(">f", value))[0]
        matrix = [0] * 16
        matrix[0], matrix[5] = bits(3), bits(4)
        cls.old = dict(mode="4x3", tag="12-34-56", read=12, swaps=34, pump=56, width=640, height=237,
                       generation=12, tick=999, origin=0x38FBC0, matrix=matrix, following_128_bytes=digest(b"world"),
                       task_geometry=[dict(direct_vtx_loads=131, direct_vtx_sha=digest(b"model vertices"))])
        cls.new = copy.deepcopy(cls.old)
        cls.new.update(mode="16x9", tag="12-34-60", pump=60, display_aspect="Widescreen")
        cls.new["matrix"][0] = bits(2.25)

    def fixture(self, root):
        rom = root / "synthetic.z64"
        rom.write_bytes(b"synthetic test ROM")
        route = root / "route.schedule"
        route.write_bytes(b"synthetic input sequence")
        shell = root / "fn64"
        shell.write_bytes(b"synthetic linked shell")
        boot = root / "boot.json"
        boot.write_bytes(b"{}")
        inputs = {key: {"path": str(path), "sha256": gate.file_hash(path)} for key, path in
                  (("shell", shell), ("rom", rom), ("boot_context", boot), ("controller_replay", route))}
        hashes = {key: value["sha256"] for key, value in inputs.items()}
        pair = {}
        for row, field, raw in zip((self.old, self.new), (self.original, self.wide), self.source):
            d = root / row["mode"]
            d.mkdir()
            (d / "inputs.json").write_text(json.dumps(dict(schema="fn64.wm2000-capture-inputs.v1",
                mode=row["mode"], inputs=inputs, before=hashes, after=hashes)))
            (d / "inputs.log").write_text(f"{rom}: OK\n")
            (d / "run.log").write_text(
                "[fn64-stack] recompiler : rs (fn64-cpu-runtime)\n"
                "[fn64-stack] game       : linked\n[fn64-stack] renderer   : wgpu\n"
                f"[fn64-shell] loading ROM from {rom}\n"
                f"[fn64-route] schedule={route} sha256={digest(route.read_bytes())} phases=1\n"
                "[fn64-exit-diagnostic] path=wm2000-field-capture threads=1 detached=0\n")
            field_row = {k: v for k, v in row.items() if k != "mode"}
            field_row.update(rgba_sha256=digest(field), rgba16le_sha256=digest(raw),
                             requested_mode=row["mode"], match_active=True,
                             display_aspect="Original" if row["mode"] == "4x3" else "Widescreen")
            (d / "fields.jsonl").write_text(json.dumps(field_row) + "\n")
            pair["old" if row["mode"] == "4x3" else "new"] = dict(field_row, mode=row["mode"])
            (d / (row["tag"] + ".rgba")).write_bytes(field)
            (d / (row["tag"] + ".rgba16le")).write_bytes(raw)
        path = root / "pair.json"
        path.write_text(json.dumps(pair))
        return path

    def add_first_geometry(self, root, mode, native, read, scale=2):
        d = root / mode
        inputs = d / "inputs.json"
        inputs.write_text(json.dumps(dict(json.loads(inputs.read_text()), render_scale=f"{scale}x")))
        selected = json.loads((d / "fields.jsonl").read_text())
        native = bytearray(native)
        for y in range(196):
            for x in range(640):
                i = 4 * (y * 640 + x)
                native[i] = min(255, max(0, native[i] + 4 * (x % 3 - 1)))
        tag = f"{read}-33-50"
        raw = source_pixels(native)
        row = dict(selected, tag=tag, read=read, swaps=33, pump=50, rgba_sha256=digest(native),
                   rgba16le_sha256=digest(raw))
        (d / "fields.jsonl").write_text(json.dumps(row) + "\n" + json.dumps(selected) + "\n")
        (d / (tag + ".rgba")).write_bytes(native)
        (d / (tag + ".rgba16le")).write_bytes(raw)
        enhanced = bytearray()
        for y in range(237):
            line = bytearray()
            for x in range(640):
                i = (y * 640 + x) * 4
                pixel = native[i:i+4]
                varies = (y < 196 and 0 < x < 639 and
                          native[i-4] < pixel[0] < native[i+4])
                for dx in range(scale):
                    line.extend((pixel[0] + ((-1 if dx < scale//2 else 1) if varies else 0), *pixel[1:]))
            enhanced.extend(line * scale)
        (d / "geometry.rgba").write_bytes(enhanced)
        (d / "geometry.json").write_text(json.dumps(dict(field=tag, scale=scale, origin=row["origin"],
            width=640*scale, height=237*scale, rgba_sha256=digest(enhanced))))
        return tag

    def test_enhanced_frame_requires_a_recorded_request_for_its_density(self):
        with tempfile.TemporaryDirectory() as t:
            root = Path(t)
            mode = root / "16x9"
            mode.mkdir()
            (mode / "geometry.json").write_text('{"scale":2}')
            for receipt in ({}, {"render_scale": "4x"}):
                (mode / "inputs.json").write_text(json.dumps(receipt))
                with self.assertRaisesRegex(gate.EvidenceError, "capture requested"):
                    gate.enhanced_field(root, "16x9", 2)

    def test_geometry_cells_require_material_mean_alpha_and_detail_inside_native_neighborhood(self):
        native = bytes((20,30,40,255, 80,90,100,255, 180,190,200,255))
        for scale in (2, 4):
            replicated = b"".join(native[i:i+4]*scale for i in range(0, len(native), 4)) * scale
            varied = bytearray(replicated)
            for dy in range(scale):
                for dx in range(scale):
                    i = 4*(dy*3*scale + scale + dx)
                    varied[i] += -4 if dx < scale//2 else 4
            with self.subTest(scale=scale):
                self.assertEqual(gate.subpixel_detail(native, varied, 3, 1, scale)["nonflat_pixels"], 1)
                with self.assertRaisesRegex(gate.EvidenceError, "non-flat"):
                    gate.subpixel_detail(native, replicated, 3, 1, scale)
                for channel, delta, reason in [(0, 16, "cell average"), (3, -1, "alpha")]:
                    changed = varied.copy()
                    changed[channel] += delta
                    with self.assertRaisesRegex(gate.EvidenceError, reason):
                        gate.subpixel_detail(native, changed, 3, 1, scale)
                flat = bytes((100,100,100,255))
                noise = bytes((96,100,100,255,104,100,100,255))*(scale*scale//2)
                with self.assertRaisesRegex(gate.EvidenceError, "native color neighborhood"):
                    gate.subpixel_detail(flat, noise, 1, 1, scale)

    def test_subpixel_silhouette_may_move_only_to_observed_material_colors(self):
        light, dark = bytes((225,194,161,255)), bytes((24,32,41,255))
        for scale in (2, 4):
            def diagonal(n):
                return b"".join(light if x >= y else dark for y in range(n) for x in range(n))
            geometry = diagonal(3 * scale)
            result = gate.subpixel_detail(diagonal(3), geometry, 3, 3, scale)
            self.assertEqual(result["material_edge_cells"], 3)
            changed = bytearray(geometry)
            changed[4 * 3 * scale:4 * 3 * scale + 4] = bytes((90, 180, 41, 255))
            with self.assertRaisesRegex(gate.EvidenceError, "cell average"):
                gate.subpixel_detail(diagonal(3), changed, 3, 3, scale)

    def test_scale_checks_runtime_fields_independently_and_compares_only_matched_poses(self):
        with tempfile.TemporaryDirectory() as t, patch.object(gate, "NWXE_SHA256", digest(b"synthetic test ROM")):
            root = Path(t)
            pair = self.fixture(root)
            old = self.add_first_geometry(root, "4x3", self.original, 11)
            wide = self.add_first_geometry(root, "16x9", self.wide, 11)
            result = gate.verify(pair, render_scale=2)
            evidence = result["render_geometry"]
            self.assertTrue(evidence["same_guest_pose"])
            self.assertTrue(evidence["paired_HUD"]["clock"])
            self.assertTrue(result["HUD"]["clock"])
            info = evidence["first_complete_fields"]["4x3"]
            self.assertEqual((info["field"], info["controller_read"], info["runtime_sha256"]),
                             (old, 11, result["inputs"]["shell"]))
            self.assertNotEqual(result["original"], old)
            # Each first completed image may belong to a different controller read.
            d = root / "16x9"
            lines = (d / "fields.jsonl").read_text().splitlines()
            row = dict(json.loads(lines[0]), tag="10-33-49", read=10, pump=49)
            (d / "fields.jsonl").write_text(json.dumps(row) + "\n" + lines[1] + "\n")
            metadata = json.loads((d / "geometry.json").read_text())
            metadata["field"] = row["tag"]
            (d / "geometry.json").write_text(json.dumps(metadata))
            for ext in (".rgba", ".rgba16le"):
                (d / (wide+ext)).rename(d / (row["tag"]+ext))
            result = gate.verify(pair, render_scale=2)
            self.assertFalse(result["render_geometry"]["same_guest_pose"])
            self.assertNotIn("paired_camera", result["render_geometry"])
            self.assertTrue(result["HUD"]["clock"])
            for key, value, reason in (("field", "77-88-99", "occur once"), ("scale", 4, "geometry scale"),
                                       ("origin", 0x3c7fc0, "VI origin"), ("width", 640, "extent"),
                                       ("rgba_sha256", "00"*32, "geometry bytes")):
                (d / "geometry.json").write_text(json.dumps(dict(metadata, **{key: value})))
                with self.subTest(key=key), self.assertRaisesRegex(gate.EvidenceError, reason):
                    gate.enhanced_field(root, "16x9", 2)

    def test_complete_linked_pair_and_hud(self):
        with tempfile.TemporaryDirectory() as t:
            pair = self.fixture(Path(t))
            with patch.object(gate, "NWXE_SHA256", digest(b"synthetic test ROM")):
                result = gate.verify(pair)
                self.assertEqual(result["scope"], "camera-and-HUD")
                self.assertTrue(result["HUD"]["clock"])

    def test_stretch_and_zoom_fail(self):
        for name, field in (("stretch", self.original), ("zoom", pattern(True, zoom=True))):
            with self.subTest(name=name), self.assertRaisesRegex(gate.EvidenceError, "scene center"):
                gate.camera_image(self.original, field)

    def test_black_mirrored_or_tiled_side_margins_fail_even_with_exact_center(self):
        for mode in ("black", "mirror", "tile"):
            banded = bytearray(self.wide)
            for y in range(237):
                for x in range(80):
                    sources = [(x, x+80), (639-x, 559-x)] if mode == "tile" else [(x, 159-x), (639-x, 480+x)]
                    for dst, src in sources:
                        off = 4 * (y * 640 + dst)
                        i = 4 * (y * 640 + src)
                        banded[off:off+4] = bytes((0, 0, 0, 255)) if mode == "black" else self.wide[i:i+4]
            with self.subTest(mode=mode), self.assertRaisesRegex(gate.EvidenceError, "side"):
                gate.camera_image(self.original, banded)

    def test_wrong_matrix_frame_or_model_fails(self):
        for field, value in (("read", 13), ("swaps", 32), ("origin", 0x3c7fc0), ("matrix", self.old["matrix"]),
                             ("task_geometry", [dict(direct_vtx_loads=131, direct_vtx_sha=digest(b"different"))])):
            with self.subTest(field=field), self.assertRaises(gate.EvidenceError):
                gate.check_pair(self.old, dict(self.new, **{field: value}))
        matrix = self.new["matrix"].copy()
        matrix[5] = 0
        with self.assertRaisesRegex(gate.EvidenceError, "outside M00"):
            gate.check_pair(self.old, dict(self.new, matrix=matrix))

    def test_world_can_pass_with_stretched_hud_but_full_gate_rejects_it(self):
        cutoff = 4 * 640 * 202
        incorrect = self.wide[:cutoff] + self.original[cutoff:]
        gate.camera_image(self.original, incorrect)
        with self.assertRaisesRegex(gate.EvidenceError, "HUD"):
            gate.check_hud(self.original, incorrect)

    def test_reference_capture_and_substituted_post_vi_pixels_fail(self):
        with tempfile.TemporaryDirectory() as t, patch.object(gate, "NWXE_SHA256", digest(b"synthetic test ROM")):
            root = Path(t)
            pair = self.fixture(root)
            log = root / "16x9/run.log"
            native = log.read_text()
            for invalid in ("Mupen64Plus Rice\n", native.replace("renderer   : wgpu", "renderer   : reference")):
                log.write_text(invalid)
                with self.assertRaisesRegex(gate.EvidenceError, "linked fn64"):
                    gate.verify(pair)
            log.write_text(native)
            (root / "16x9" / (self.new["tag"] + ".rgba")).write_bytes(self.original)
            with self.assertRaisesRegex(gate.EvidenceError, "native rgba_sha256"):
                gate.verify(pair)

    def test_mixed_builds_or_boot_inputs_cannot_prove_native_widescreen(self):
        for key in ("shell", "boot_context"):
            with self.subTest(key=key), tempfile.TemporaryDirectory() as t:
                root = Path(t)
                pair = self.fixture(root)
                path = root / "16x9/inputs.json"
                receipt = json.loads(path.read_text())
                changed = digest(b"another build")
                receipt["before"][key] = receipt["after"][key] = receipt["inputs"][key]["sha256"] = changed
                path.write_text(json.dumps(receipt))
                with patch.object(gate, "NWXE_SHA256", digest(b"synthetic test ROM")):
                    with self.assertRaisesRegex(gate.EvidenceError, f"{key} differs between cameras"):
                        gate.verify(pair)

    def test_baseline_detects_one_changed_byte_in_each_native_stage(self):
        for mode, key, suffix, label in (("4x3", "rgba16le_sha256", ".rgba16le", "guest VI source"),
                                         ("16x9", "rgba_sha256", ".rgba", "delivered post-VI field")):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as t, patch.object(
                    gate, "NWXE_SHA256", digest(b"synthetic test ROM")):
                root = Path(t)
                pair = self.fixture(root)
                baseline = gate.verify(pair)
                chosen = json.loads(pair.read_text())
                row = chosen["old" if mode == "4x3" else "new"]
                source = root / mode / (row["tag"] + suffix)
                changed = bytearray(source.read_bytes())
                changed[0] ^= 1
                source.write_bytes(changed)
                row[key] = digest(changed)
                field_log = root / mode / "fields.jsonl"
                field_log.write_text(json.dumps({k: v for k, v in row.items() if k != "mode"}) + "\n")
                pair.write_text(json.dumps(chosen))
                # The camera, HUD and per-run hash checks accept a subpixel colour change.
                current = gate.verify(pair)
                with self.assertRaisesRegex(gate.EvidenceError, label):
                    gate.compare_baseline(current, baseline)
                current["inputs"]["shell"] = digest(b"rebuilt shell")
                current["fields"][mode][key] = baseline["fields"][mode][key]
                self.assertEqual(gate.compare_baseline(current, baseline)["shell"], baseline["inputs"]["shell"])

    def test_wrong_rom_schedule_and_edited_pair_descriptor_fail(self):
        with tempfile.TemporaryDirectory() as t:
            root = Path(t)
            pair = self.fixture(root)
            with self.assertRaisesRegex(gate.EvidenceError, "original NWXE ROM"):
                gate.verify(pair)
            route = root / "route.schedule"
            route.write_bytes(b"another route")
            with self.assertRaisesRegex(gate.EvidenceError, "schedule digest"):
                gate.verify(pair)
            route.write_bytes(b"synthetic input sequence")
            chosen = json.loads(pair.read_text())
            chosen["new"]["matrix"][0] = 0
            pair.write_text(json.dumps(chosen))
            with patch.object(gate, "NWXE_SHA256", digest(b"synthetic test ROM")), self.assertRaisesRegex(
                    gate.EvidenceError, "disagrees with the native field log"):
                gate.verify(pair)


if __name__ == "__main__":
    unittest.main()
