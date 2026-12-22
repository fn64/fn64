"""Unit tests for save_manifest.py: python3 -B tools/stage-d/test_save_manifest.py

SOURCE is synthetic: made-up IDs in the shape of the ares save table."""

import contextlib
import hashlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import save_manifest  # noqa: E402

SOURCE = r'''
auto load() -> void {
  char region_code = data[0x3e];
  string region = "NTSC";
  switch(region_code) {
  case 'E': region = "NTSC"; break;  //one
  case 'J': region = "NTSC"; break;
  case 'P': region = "PAL";  break;
  case 0:   region = "NTSC,PAL,MPAL"; break;
  }
  string id;
  id.append((char)data[0x3b]);
  id.append((char)data[0x3c]);
  id.append((char)data[0x3d]);
  u8 revision = data[0x3f];

  u32 eeprom  = 0;      //512_B or 2_KiB
  u32 sram    = 0;
  u32 flash   = 0;
  string flashModel;
  bool cpak = false;
  bool rpak = false;
  bool dd   = id.beginsWith("C");

  if(id == "ZQ1") {eeprom = 512; cpak = true;}   //if(id == "ZQX") {sram = 32_KiB;}
  if(id == "ZQ2") {eeprom = 2_KiB;}
  if(id == "ZQ3") {sram = 32_KiB;}
  if(id == "ZQ4") {sram = 96_KiB;}
  if(id == "ZQ5") {flash = 128_KiB; flashModel = "Unknown"; rpak = true;}
  if(id == "ZQ6") {cpak = true;}
  if(id == "ZR1") {
    if(region_code == 'J' && revision < 2) {sram = 32_KiB;}
    else {eeprom = 2_KiB;}
    rpak = true;
  }
  if(id == "ZR2") {
    if(region_code == 'J') {eeprom = 2_KiB; rpak = true;}
    else {cpak = true;}
  }
  if(id == "ZR3" && region_code == 'J') {eeprom = 512;}
  if(id == "ZR4") {
    if(region_code == 'J' && revision == 3) {rpak = true;}
    eeprom = 512;
  }
  if(id == "ZQ3") {cpak = true;}

  bool cpaks[4] = {false, false, false, false};
  if(id(1) == 'E' && id(2) == 'D') {
    n8 config = data[0x3f];
    if(config.bit(4,7) == 1) {eeprom = 512;}
  }
  if(eeprom) { s += "EEPROM"; }
}
'''
TABLE = '  if(id == "ZQ1")'


def save(device, size):
    return {"device": device, "bytes": size}


def rows(source=SOURCE, **kw):
    doc = json.loads(save_manifest.generate(source.encode(), **kw))
    return {(r["code"], chr(r["region"]), r["revision"]): r["saves"][0] for r in doc["rows"]}


class Generate(unittest.TestCase):
    def test_every_device_and_capacity(self):
        got = rows()
        for code, expected in (("ZQ1", save("eeprom", 512)), ("ZQ2", save("eeprom", 2048)),
                               ("ZQ3", save("sram", 32768)), ("ZQ4", save("sram", 98304)),
                               ("ZQ5", save("flash", 131072)), ("ZQ6", save("none", 0))):
            self.assertEqual([got[code, region, rev] for region in "EJP\0" for rev in (0, 7)], [expected] * 8, code)

    def test_revision_threshold_splits_adjacent_revisions(self):
        got = rows()
        self.assertEqual([got["ZR1", "J", rev] for rev in range(4)],
                         [save("sram", 32768)] * 2 + [save("eeprom", 2048)] * 2)
        for op, expected in (("<=", "SSSE"), (">", "EEES"), (">=", "EESS"), ("==", "EESE"), ("!=", "SSES")):
            got = rows(SOURCE.replace("revision < 2", f"revision {op} 2"))
            self.assertEqual("".join(got["ZR1", "J", rev]["device"][0].upper() for rev in range(4)), expected, op)

    def test_regions_of_one_code_differ(self):
        got = rows()
        self.assertEqual([got["ZR1", region, 0] for region in "JE"], [save("sram", 32768), save("eeprom", 2048)])
        self.assertEqual([got["ZR2", region, 0] for region in "JEP"],
                         [save("eeprom", 2048), save("none", 0), save("none", 0)])

    def test_a_region_no_statement_covers_is_absent_not_none(self):
        got = rows()
        self.assertEqual(got["ZR3", "J", 0], save("eeprom", 512))
        self.assertNotIn(("ZR3", "E", 0), got)

    def test_a_predicate_that_only_changes_a_pak_keeps_the_save(self):
        self.assertEqual({r["bytes"] for k, r in rows().items() if k[0] == "ZR4"}, {512})

    def test_a_later_statement_for_the_same_code_adds_to_it(self):
        self.assertEqual(rows()["ZQ3", "E", 0], save("sram", 32768))
        with self.assertRaisesRegex(save_manifest.SourceError, "conflicting"):
            rows(SOURCE.replace(TABLE, '  if(id == "ZQ3") {eeprom = 512;}\n' + TABLE))

    def test_commented_out_statements_and_uncovered_headers_are_absent(self):
        got = rows()
        self.assertFalse({"ZQX", "ZED"} & {code for code, _, _ in got})
        self.assertEqual({region for _, region, _ in got}, set("EJP\0"))
        self.assertEqual({rev for _, _, rev in got}, set(range(8)))

    def test_domain_must_pass_the_highest_threshold(self):
        self.assertIn(("ZR1", "J", 4), rows(max_revision=4))
        for bad in (3, 256):
            with self.assertRaisesRegex(save_manifest.SourceError, "max-revision"):
                rows(max_revision=bad)

    def test_unknown_constructs_are_refused(self):
        for old, new in (
            ("u8 revision = data[0x3f];", "i8 revision = data[0x3f];"),
            ("char region_code = data[0x3e];", "char region_code = data[0x3d];"),
            ("revision < 2", "revision < 2 || true"),
            ("revision < 2", "crc < 2"),
            ("revision < 2", "revision < 02"),
            ('id == "ZR3"', 'id != "ZR3"'),
            ('id == "ZR3"', 'id == "ZRE3"'),
            ('id == "ZR3"', 'id == "ZED"'),
            ("eeprom = 2_KiB;", "eeprom += 2_KiB;"),
            ("eeprom = 2_KiB;", "eeprom = 2_MiB;"),
            ("{eeprom = 2_KiB;}\n  if", "{eeprom = 1_KiB;}\n  if"),
            ("u32 sram    = 0;", "u32 sram    = 32_KiB;"),
            ("bool cpaks[4]", "bool paks[4]"),
            ('  if(eeprom) {', '  if(id == "ZQ1") {flash = 128_KiB;}\n  if(eeprom) {'),
        ):
            with self.subTest(new=new):
                self.assertIn(old, SOURCE)
                with self.assertRaises(save_manifest.SourceError):
                    rows(SOURCE.replace(old, new))


class Validate(unittest.TestCase):
    def setUp(self):
        self.doc = {"schema": save_manifest.SCHEMA, "source_digest": "a" * 64,
                    "rows": [{"code": "ZQ1", "region": 69, "revision": 0, "saves": [save("eeprom", 512)]}]}

    def refused(self, doc) -> None:
        with self.assertRaises(save_manifest.SourceError):
            save_manifest.validate(doc if isinstance(doc, bytes) else json.dumps(doc).encode())

    def test_shape(self):
        save_manifest.validate(json.dumps(self.doc).encode())
        for key, value in (("schema", "v2"), ("source_digest", "A" * 64), ("rows", {}), ("extra", 1)):
            self.refused(self.doc | {key: value})
        row = self.doc["rows"][0]
        for key, value in (("code", "ZQ"), ("code", "Z\u00e9Q"), ("region", 256), ("region", "E"), ("region", True),
                           ("revision", -1), ("revision", 1.0), ("saves", []), ("saves", [save("sram", 32768)] * 2),
                           ("saves", [save("sram", 512)]), ("saves", [save("pak", 0)]), ("saves", [save("none", 512)]),
                           ("saves", [save("eeprom", 512) | {"x": 1}]), ("extra", 1)):
            with self.subTest(key=key, value=value):
                self.refused(self.doc | {"rows": [row | {key: value}]})
        self.refused(self.doc | {"rows": [row, row | {"saves": [save("sram", 32768)]}]})
        self.refused(b'{"schema": "x", "schema": "y"}')
        self.refused(b"[" * 100_000)
        text = json.dumps(self.doc)
        self.refused(text.replace('"region": 69', '"region": -0').encode())
        self.refused(self.doc | {"rows": [["ZQ1", 69, 0, [save("eeprom", 512)]]]})
        self.refused(self.doc | {"rows": [row | {"saves": [["eeprom", 512]]}]})
        self.refused(self.doc | {"rows": [row | {"saves": [{"device": {"eeprom": None}, "bytes": 512}]}]})

    def test_only_utf8_without_a_bom_is_read(self):
        """src/save_manifest.rs holds the same cases."""
        text = json.dumps(self.doc)
        for data in (*(text.encode(e) for e in ("utf-16-le", "utf-16-be", "utf-16", "utf-32-le", "utf-8-sig")),
                     text.replace("ZQ1", "Z\u00e91").encode("latin-1")):
            with self.subTest(data=data[:8]):
                self.refused(data)


class ExpectedBinding(unittest.TestCase):
    def setUp(self):
        def row(region, device, size):
            return {"code": "ZQ1", "region": ord(region), "revision": 1, "saves": [save(device, size)]}
        self.data = json.dumps({"schema": save_manifest.SCHEMA, "source_digest": "a" * 64, "rows": [
            row("J", "eeprom", 2048), row("E", "none", 0), row("P", "sram", 98304)]}).encode()
        self.manifest = save_manifest.Manifest(self.data)

    def rom(self, tail):
        return b"\x80\x37\x12\x40".ljust(0x3b, b"\0") + tail

    def test_fields_come_from_the_manifest_and_the_header(self):
        rom = self.rom(b"ZQ1J\x01")
        common = {"source_digest": "a" * 64, "manifest_digest": hashlib.sha256(self.data).hexdigest()}
        self.assertEqual(self.manifest.expect(rom).fields, common | {
            "input_digest": hashlib.sha256(rom).hexdigest(), "matched_tuple": [[90, 81, 49], 74, 1],
            "resolution_state": "declared", "effective_profile": "Eeprom16k"})
        for tail in (b"ZQ1J\x02", b"ZQ1D\x01", b"ZQ2J\x01", b"\xff\xff\xffJ\x01"):
            self.assertEqual(self.manifest.expect(self.rom(tail)).fields["resolution_state"], "unresolved")
        for tail in (b"ZQ1E\x01", b"ZQ1P\x01"):
            self.assertIsNone(self.manifest.expect(self.rom(tail)).fields)
        with self.assertRaises(save_manifest.SourceError):
            self.manifest.expect(rom[:0x3c])


class Cli(unittest.TestCase):
    def test_source_is_pinned_and_output_is_private(self):
        with tempfile.TemporaryDirectory() as tmp:
            source, out = Path(tmp) / "s.cpp", Path(tmp) / "m.json"
            source.write_text(SOURCE)
            digest = hashlib.sha256(source.read_bytes()).hexdigest()
            command = ["generate", "--source", str(source), "--out", str(out)]
            stdout, stderr = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                self.assertEqual(save_manifest.main(command), 1)
                self.assertFalse(out.exists())
                self.assertEqual(save_manifest.main([*command, "--source-sha256", digest]), 0)
                self.assertEqual(save_manifest.main(["check", str(out)]), 0)
            self.assertIn(digest, stderr.getvalue())
            self.assertEqual(out.stat().st_mode & 0o777, 0o600)
            self.assertEqual(json.loads(out.read_text())["source_digest"], digest)
            self.assertIn(hashlib.sha256(out.read_bytes()).hexdigest(), stdout.getvalue())


if __name__ == "__main__":
    unittest.main()
