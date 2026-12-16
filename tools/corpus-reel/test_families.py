import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import families  # noqa: E402
from families import Header, Member  # noqa: E402

A, B, C, D, E_ = ("a" * 64, "b" * 64, "c" * 64, "d" * 64, "e" * 64)  # synthetic keys


def rom(code="NXX", country="E", revision=0, size=0x2000, body=b"", fill=0):
    """A big-endian synthetic dump: a header with the given code, then `body`, then `fill` up to `size`."""
    data = bytearray(size)
    data[0:4] = bytes.fromhex("80371240")
    data[0x3B:0x3E] = code.encode()
    data[0x3E] = ord(country)
    data[0x3F] = revision
    data[0x40:0x40 + len(body)] = body
    if fill:
        data[0x40 + len(body):] = bytes([fill]) * (size - 0x40 - len(body))
    return bytes(data)


def v64(data: bytes) -> bytes:
    out = bytearray(data)
    out[0::2], out[1::2] = data[1::2], data[0::2]
    return bytes(out)


def n64(data: bytes) -> bytes:
    out = bytearray(data)
    out[0::4], out[1::4], out[2::4], out[3::4] = data[3::4], data[2::4], data[1::4], data[0::4]
    return bytes(out)


class Library:
    """Files by name, the way `classify` reads them."""

    def __init__(self, **roms):
        self.roms = roms

    def member(self, key, name, verified=False):
        data = self.roms[name]
        return Member(key, families.parse_header(data[:64], len(data)), name, verified)

    def load(self, path):
        return self.roms[path]


class Normalize(unittest.TestCase):
    def test_all_three_byte_orders_normalize_to_the_same_bytes(self):
        big = rom(body=b"hello world!" * 9)
        self.assertEqual(families.normalize(v64(big)), big)
        self.assertEqual(families.normalize(n64(big)), big)
        self.assertEqual(families.normalize(big), big)

    def test_an_unknown_byte_order_is_an_error(self):
        with self.assertRaises(families.FamilyError):
            families.normalize(b"\x00\x01\x02\x03" + bytes(60))

    def test_the_header_reads_the_same_in_every_byte_order(self):
        big = rom(code="NWX", country="J", revision=2, size=0x4000)
        for data in (big, v64(big), n64(big)):
            self.assertEqual(families.parse_header(data[:64], len(data)), Header("NWX", "J", 2, 0x4000))

    def test_read_header_uses_the_file_size(self):
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "x.v64"
            p.write_bytes(v64(rom(code="NAB", size=0x3000)))
            self.assertEqual(families.read_header(p), Header("NAB", "E", 0, 0x3000))


class Relate(unittest.TestCase):
    def test_the_same_image_needs_an_equal_overlap_and_the_tail_is_named(self):
        base = rom(body=b"x" * 100)
        self.assertEqual(families.relate(base, base + bytes([255]) * 64), families.Relation(0, "uniform"))
        self.assertEqual(families.relate(base, base + base[:100]), families.Relation(0, "repeat"))
        self.assertEqual(families.relate(base, base + b"\x00\x01" * 32), families.Relation(0, "data"))
        self.assertTrue(families.relate(base, base + bytes(64)).same_image)
        changed = bytearray(base)
        changed[0x50] ^= 1
        self.assertFalse(families.relate(base, bytes(changed) + bytes(8)).same_image)

    def test_differing_bytes_are_counted_and_capped(self):
        a = rom(size=0x20000)
        b = bytearray(a)
        b[0x500] ^= 1
        b[0x9000] ^= 1
        self.assertEqual(families.relate(a, bytes(b)).ndiff, 2)
        c = bytearray(a)
        c[0x100:0x100 + families.MAX_COUNTED_DIFFS + 10] = bytes(x ^ 0xFF for x in a[0x100:0x100 + families.MAX_COUNTED_DIFFS + 10])
        self.assertIsNone(families.relate(a, bytes(c)).ndiff)

    def test_the_shorter_dump_goes_first(self):
        with self.assertRaises(families.FamilyError):
            families.relate(b"abcd", b"abc")


class Classify(unittest.TestCase):
    def roles(self, lib, members):
        return {k[0]: (v.role, v.of[0] if v.of else None) for k, v in families.classify(members, lib.load).items()}

    def test_a_lone_rom_is_its_own_primary(self):
        lib = Library(one=rom())
        out = families.classify([lib.member(A, "one")], lib.load)
        self.assertEqual((out[A].role, out[A].of), ("primary", None))

    def test_a_byte_swapped_and_padded_copy_is_padded_not_modified(self):
        base = rom(body=b"game" * 50)
        lib = Library(stock=base, swapped=v64(base + bytes([255]) * 0x1000))
        out = families.classify([lib.member(A, "stock"), lib.member(B, "swapped")], lib.load)
        self.assertEqual((out[A].role, out[B].role, out[B].of), ("primary", "padded", A))
        self.assertIn("4096 bytes longer (one repeated byte)", out[B].note)

    def test_a_doubled_dump_and_a_dump_with_trailing_data_are_padded_too(self):
        base = rom(body=b"game" * 50)
        lib = Library(stock=base, doubled=base + base, noisy=base + bytes(range(256)) * 16)
        out = families.classify([lib.member(A, "stock"), lib.member(B, "doubled"), lib.member(C, "noisy")], lib.load)
        self.assertEqual((out[B].role, out[C].role), ("padded", "padded"))
        self.assertIn("the image again", out[B].note)
        self.assertIn("other trailing data", out[C].note)

    def test_the_other_country_is_a_region_and_the_other_revision_a_revision(self):
        lib = Library(us=rom(body=b"us"), jp=rom(country="J", body=b"jp"), us1=rom(revision=1, body=b"us1"))
        out = self.roles(lib, [lib.member(A, "us"), lib.member(B, "jp"), lib.member(C, "us1")])
        self.assertEqual(out, {"a": ("primary", None), "b": ("region", "a"), "c": ("revision", "a")})

    def test_the_usa_lowest_revision_is_the_representative_whatever_the_input_order(self):
        lib = Library(jp=rom(country="J"), us1=rom(revision=1, body=b"1"), us0=rom(body=b"0"))
        out = self.roles(lib, [lib.member(A, "jp"), lib.member(B, "us1"), lib.member(C, "us0")])
        self.assertEqual(out["c"], ("primary", None))

    def test_same_header_different_bytes_is_modified_and_says_by_how_much(self):
        stock = rom(body=b"s" * 200)
        hack = bytearray(stock)
        hack[0x80] ^= 0xFF
        lib = Library(stock=stock, hack=bytes(hack))
        out = families.classify([lib.member(A, "stock", verified=True), lib.member(B, "hack")], lib.load)
        self.assertEqual((out[A].role, out[B].role, out[B].of, out[B].note), ("primary", "modified", A, f"differs from {A[:12]} by 1 byte"))

    def test_a_verified_name_picks_the_stock_image_over_a_shorter_one(self):
        stock = rom(size=0x3000, body=b"s" * 100)
        other = rom(size=0x2000, body=b"o" * 100)
        lib = Library(stock=stock, other=other)
        out = families.classify([lib.member(A, "stock", verified=True), lib.member(B, "other")], lib.load)
        self.assertEqual((out[A].role, out[B].role), ("primary", "modified"))

    def test_without_a_marker_the_only_shortest_image_is_stock(self):
        short = rom(size=0x2000, body=b"s" * 100)
        long = rom(size=0x3000, body=b"l" * 100)
        lib = Library(short=short, long=long)
        out = families.classify([lib.member(A, "short"), lib.member(B, "long")], lib.load)
        self.assertEqual((out[A].role, out[B].role, out[A].note), ("primary", "modified", ""))

    def test_with_no_way_to_tell_every_differing_image_is_modified_and_the_note_says_so(self):
        lib = Library(x=rom(body=b"x" * 50), y=rom(body=b"y" * 50), z=rom(body=b"z" * 50))
        out = families.classify([lib.member(A, "x"), lib.member(B, "y"), lib.member(C, "z")], lib.load)
        self.assertEqual(out[A].role, "primary")
        self.assertIn("not identifiable", out[A].note)
        self.assertEqual({out[B].role, out[C].role}, {"modified"})

    def test_a_non_lead_header_version_with_two_unmarked_images_is_a_revision_that_says_so(self):
        lib = Library(us=rom(body=b"u"), r1a=rom(revision=1, body=b"a" * 10), r1b=rom(revision=1, body=b"b" * 10))
        out = families.classify([lib.member(A, "us"), lib.member(B, "r1a"), lib.member(C, "r1b")], lib.load)
        self.assertEqual((out[B].role, out[C].role), ("revision", "revision"))
        self.assertIn("2 differing images share this header", out[B].note)

    def test_a_padded_copy_of_a_modified_image_hangs_off_that_image(self):
        stock = rom(body=b"s" * 50)
        mod = rom(body=b"m" * 50)
        lib = Library(stock=stock, mod=mod, modpad=mod + bytes(0x1000))
        out = families.classify([lib.member(A, "stock", verified=True), lib.member(B, "mod"), lib.member(C, "modpad")], lib.load)
        self.assertEqual((out[B].role, out[C].role, out[C].of), ("modified", "padded", B))

    def test_roles_are_stable_under_input_order(self):
        lib = Library(stock=rom(body=b"s"), padded=rom(size=0x3000, body=b"s"), jp=rom(country="J", body=b"j"), mod=rom(body=b"m"))
        members = [lib.member(A, "stock", verified=True), lib.member(B, "padded"), lib.member(C, "jp"), lib.member(D, "mod")]
        want = {k: v.role for k, v in families.classify(members, lib.load).items()}
        for shuffled in (members[::-1], members[2:] + members[:2]):
            self.assertEqual({k: v.role for k, v in families.classify(shuffled, lib.load).items()}, want)
        self.assertEqual(want, {A: "primary", B: "padded", C: "region", D: "modified"})

    def test_other_game_codes_never_mix_and_a_bad_code_is_a_family_of_one(self):
        lib = Library(a=rom(code="NAA"), b=rom(code="NBB", body=b"z"), bad1=rom(code="N\x00\x00"), bad2=rom(code="N\x00\x00", body=b"q"))
        out = families.classify([lib.member(A, "a"), lib.member(B, "b"), lib.member(C, "bad1"), lib.member(D, "bad2")], lib.load)
        self.assertEqual({v.role for v in out.values()}, {"primary"})

    def test_verified_names(self):
        self.assertTrue(families.is_verified_name("/x/Game (U) [!].z64"))
        self.assertTrue(families.is_verified_name("/x/Game (U) (!).n64"))
        self.assertFalse(families.is_verified_name("/x/Game (USA).z64"))
        self.assertFalse(families.is_verified_name("/[!]dir/Game.z64"))


if __name__ == "__main__":
    unittest.main()
