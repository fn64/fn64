import json
import re
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import library  # noqa: E402
import titletags  # noqa: E402
from titletags import parse, typed_fields  # noqa: E402

A = "a" * 64


class ParseTests(unittest.TestCase):
    def test_region_revision_and_dump_flag_come_out_of_the_title(self):
        p = parse("SUPER GAME (U) (V1.1) [!]")
        self.assertEqual((p.title, p.region_tag, p.revision_tag, p.dump_tags, p.dump_status), ("SUPER GAME", "US", "v1.1", ("!",), "good"))

    def test_every_region_spelling_lands_on_one_code(self):
        for name, code in [("(USA)", "US"), ("(U)", "US"), ("(Japan)", "JP"), ("(J)", "JP"), ("(Europe)", "EU"), ("(E)", "EU"), ("(World)", "WORLD"),
                           ("(Australia)", "AU"), ("(Germany)", "DE"), ("(France)", "FR")]:
            with self.subTest(name):
                self.assertEqual(parse(f"ACMESOFT GAME {name}").region_tag, code)
                self.assertEqual(parse(f"ACMESOFT GAME {name}").title, "ACMESOFT GAME")

    def test_several_regions_keep_each_code(self):
        self.assertEqual(parse("SUPER GAME (Japan, USA)").region_tag, "JP/US")

    def test_revision_spellings(self):
        for tag, want in [("Rev A", "Rev A"), ("Rev 1", "Rev 1"), ("rev b", "Rev B"), ("V1.2", "v1.2"), ("v1.01", "v1.01"), ("Version 1.1", "v1.1")]:
            with self.subTest(tag):
                p = parse(f"SUPER GAME ({tag})")
                self.assertEqual((p.title, p.revision_tag), ("SUPER GAME", want))

    def test_dump_flags_map_to_a_status_and_the_worst_wins(self):
        for name, status in [("[!]", "good"), ("(!)", "good"), ("[b1]", "bad"), ("[o1]", "overdump"), ("[h1C]", "hack"), ("[T+Eng1.0]", "hack"),
                             ("[Trad-En]", "hack"), ("[p1]", "hack"), ("[t1]", "hack"), ("[x]", "bad"), ("[a1]", "unknown"), ("[f1]", "unknown"), ("", "unknown"),
                             ("[!] [b1]", "bad"), ("[!] [h1]", "hack"), ("[o1] [h1]", "overdump")]:
            with self.subTest(name):
                p = parse(f"SUPER GAME {name}")
                self.assertEqual((p.dump_status, p.title), (status, "SUPER GAME"))

    def test_extensions_languages_counts_and_multilanguage_marks_go(self):
        self.assertEqual(parse("SUPER GAME (En,Fr,De) (M3).z64").title, "SUPER GAME")
        self.assertEqual(parse("SUPER GAME (1).n64").title, "SUPER GAME")
        self.assertEqual(parse("Mr. Dotted Name.v64").title, "Mr. Dotted Name")

    def test_a_dot_inside_the_name_is_not_an_extension(self):
        self.assertEqual(parse("SUPER GAME Vol. 2").title, "SUPER GAME Vol. 2")

    def test_groups_it_does_not_know_stay_in_the_title(self):
        self.assertEqual(parse("SUPER GAME (Unlocked) (U)").title, "SUPER GAME (Unlocked)")
        self.assertEqual(parse("SUPER GAME (Proto) [h1C]").title, "SUPER GAME (Proto)")

    def test_a_name_that_is_only_tags_keeps_its_text(self):
        self.assertEqual(parse("[!]").title, "[!]")

    def test_a_language_list_is_not_a_region(self):
        p = parse("SUPER GAME (En,Fr,Es)")
        self.assertEqual((p.title, p.region_tag), ("SUPER GAME", ""))


class TypedFieldTests(unittest.TestCase):
    def test_the_header_country_wins_over_the_name_and_a_disagreement_is_visible(self):
        f = typed_fields("SUPER GAME (J)", "E", 0)
        self.assertEqual((f["region"], f["region_source"], f["region_tag"]), ("US", "header", "JP"))

    def test_header_U_is_australia_but_a_names_U_is_the_usa(self):
        self.assertEqual(typed_fields("SUPER GAME", "U", 0)["region"], "AU")
        self.assertEqual(typed_fields("SUPER GAME (U)", "", 0)["region"], "US")

    def test_a_header_byte_that_is_not_a_country_falls_back_to_the_name(self):
        for byte in ("", "G", "L", "7", "?"):
            with self.subTest(byte):
                f = typed_fields("SUPER GAME (Europe)", byte, 0)
                self.assertEqual((f["region"], f["region_source"]), ("EU", "name"))

    def test_no_header_and_no_tag_is_unknown(self):
        f = typed_fields("SUPER GAME", "", 0)
        self.assertEqual((f["region"], f["region_source"]), ("", ""))

    def test_several_name_regions_with_no_header_are_multi(self):
        f = typed_fields("SUPER GAME (Japan, USA)", "", 0)
        self.assertEqual((f["region"], f["region_tag"]), ("MULTI", "JP/US"))

    def test_the_revision_is_the_names_tag_else_the_header_version_byte(self):
        self.assertEqual(typed_fields("SUPER GAME (Rev A)", "E", 2)["revision_label"], "Rev A")
        self.assertEqual(typed_fields("SUPER GAME", "E", 2)["revision_label"], "v1.2")
        self.assertEqual(typed_fields("SUPER GAME", "E", 0)["revision_label"], "")

    def test_the_raw_name_is_kept_beside_the_clean_title(self):
        f = typed_fields("SUPER GAME (U) [!]", "E", 0)
        self.assertEqual((f["title"], f["title_raw"], f["dump_status"], f["dump_tags"]), ("SUPER GAME", "SUPER GAME (U) [!]", "good", ["!"]))

    def test_every_header_and_name_code_is_a_known_region_and_every_field_is_a_library_field(self):
        t = titletags.tables()
        known = set(t["regions"])
        self.assertLessEqual(set(t["header_country"].values()), known)
        self.assertLessEqual(set(t["name_region"].values()), known)
        fields = set(library.LibraryEntry.__dataclass_fields__)
        self.assertLessEqual(set(typed_fields("X", "E", 0)), fields)
        self.assertLessEqual(set(t["dump_flags"].values()) - {None}, set(titletags.DUMP_STATUSES))

    def test_the_grid_has_a_chip_for_every_region_code(self):
        html = (HERE / "grid.html").read_text()
        table = dict(re.findall(r"(\b[A-Z]{2,5}): \[\"[^\"]+\", \"([^\"]+)\"\]", html))
        self.assertEqual(set(table), set(titletags.region_codes()))
        self.assertEqual(table, titletags.region_codes())


class EntryTests(unittest.TestCase):
    def build(self, title, family=None):
        with tempfile.TemporaryDirectory() as tmp:
            table = library.RomTable([library.RomRow(A, title, {"A": True, "B": None, "C": None, "NU": None}, None, None)], {}, {}, {})
            return library.build_entries(table, {}, {}, Path(tmp) / "reel", "ffmpeg", family=family, log=lambda m: None)[0]

    def test_build_entries_gives_the_clean_title_and_the_typed_fields(self):
        e = self.build("SUPER GAME (U) (Rev A) [!]", {A: {"game_code": "NXX", "country": "E", "revision": 1, "rom_size": 8,
                                                          "variant_role": "primary", "variant_of": None, "variant_note": ""}})
        self.assertEqual((e.title, e.title_raw, e.region, e.region_source, e.revision_tag, e.revision_label, e.dump_status),
                         ("SUPER GAME", "SUPER GAME (U) (Rev A) [!]", "US", "header", "Rev A", "Rev A", "good"))

    def test_a_rom_with_no_header_falls_back_to_its_name(self):
        e = self.build("SUPER GAME (J)")
        self.assertEqual((e.region, e.region_source), ("JP", "name"))

    def test_the_fields_survive_the_round_trip_and_a_v8_index_reads_with_them_unset(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            e = self.build("SUPER GAME (U) [b1]")
            library.write_library(root, [e])
            back = library.read_library(root)[0]
            self.assertEqual((back.title, back.region, back.dump_status, back.dump_tags), ("SUPER GAME", "US", "bad", ["b1"]))
            doc = json.loads((root / "library.json").read_text())
            doc["schema"] = "fn64.corpus-library.v8"
            for r in doc["roms"]:
                for k in ("title_raw", "region", "region_source", "region_tag", "revision_tag", "revision_label", "dump_status", "dump_tags"):
                    del r[k]
            (root / "library.json").write_text(json.dumps(doc))
            old = library.read_library(root)[0]
            self.assertEqual((old.region, old.dump_status, old.dump_tags), ("", "unknown", []))

    def test_the_summary_counts_sources_disagreements_and_statuses_by_id_only(self):
        a = self.build("SUPER GAME (J) [!]", {A: {"game_code": "NXX", "country": "E", "revision": 0, "rom_size": 8,
                                                  "variant_role": "primary", "variant_of": None, "variant_note": ""}})
        b = self.build("OTHER (U)")
        s = titletags.summarize([a, b])
        self.assertEqual(s["region_source"], {"header": 1, "name": 1})
        self.assertEqual(s["mismatched"], [a.id])
        self.assertEqual(s["dump_status"], {"good": 1, "unknown": 1})
        self.assertNotIn("SUPER", json.dumps(s))


if __name__ == "__main__":
    unittest.main()
