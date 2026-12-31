//! The harness's own validation.
//!
//! A wrong harness gives fast, confident, wrong answers -- strictly worse than
//! the slow loop it replaces. So the first thing it must do is reproduce a
//! result whose behaviour is already pinned elsewhere in this crate.

use super::*;

/// The primitive colour the pinned flat-triangle test uses, and its RGBA16
/// encoding, both derived BY HAND from the wire and from nothing else:
///
///   PRIM = 0x80FF4080 -> R 0x80, G 0xFF, B 0x40, A 0x80
///   RGBA16 5/5/5/1 = (0x80>>3 << 11) | (0xFF>>3 << 6) | (0x40>>3 << 1) | 1
///                  = 0x8000 | 0x07C0 | 0x0010 | 1 = 0x87D1
const PRIM_WIRE: u32 = 0x80FF_4080;
const PRIM_RGBA16: u16 = 0x87D1;

/// The pinned fixture, stated in the harness's own vocabulary.
///
/// `production::tests::a_flat_raw_triangles_pixels_reach_the_committed_guest_write_payload`
/// drives the identical packet by hand and asserts the identical bytes. This
/// builds it from `Rdp`/`Tri` instead.
fn pinned_flat_frame() -> Frame {
    Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3))
        .run()
}

#[test]
fn raw_triangle_scissor_matches_reference_pixels_and_declared_rows() {
    // An 8x4 flat span, with AA coverage visible in the low bit of RGBA16.
    for (case, mode, left, top, right, bottom, rows, columns) in [
        ("horizontal", 0, 8, 0, 20, 16, &[0, 1, 2, 3][..], 2..5),
        ("fractional top", 0, 0, 2, 32, 16, &[0, 1, 2, 3], 0..8),
        ("fractional sides", 0, 3, 0, 21, 16, &[0, 1, 2, 3], 0..6),
        ("even", 2, 0, 0, 32, 16, &[0, 2], 0..8),
        ("odd", 3, 0, 0, 32, 16, &[1, 3], 0..8),
        ("odd flag without field", 1, 0, 0, 32, 16, &[0, 1, 2, 3], 0..8),
    ] {
        let mut setup = Rdp::new(8, 4)
            .cpu_raster_only()
            .cycle(CycleType::One)
            .other_mode_low(IMAGE_READ_DISABLED_ANTIALIAS_LOW)
            .combine((0x00FF_FFFF, 0xFFFD_F6DB))
            .prim_color(IMAGE_READ_DISABLED_PRIM_WIRE)
            .state([word(0x2d, left << 12 | top), mode << 24 | right << 12 | bottom])
            .triangle(Tri::flat().left_major().edges(0.0, 8.0).rows(0..4));
        setup.other_mode_high = 0xf0; // disable dithering
        let (_, frame, mismatches) = color_target_differential(setup);
        assert!(mismatches.is_empty(), "{case}: {mismatches:?}");
        let expected = rows.iter().map(|&y| {
            (TARGET_ADDRESS + 2 * (y * 8 + columns.start), 2 * (columns.end - columns.start))
        }).collect::<Vec<_>>();
        assert_eq!(frame.write_ranges(), expected, "{case}");
    }
}

#[test]
fn raw_triangle_scissor_empty_or_reversed_emits_no_write() {
    for (left, right) in [(16, 32), (8, 8), (12, 4)] {
        let frame = Rdp::new(8, 4)
            .cpu_raster_only()
            .cycle(CycleType::One)
            .combine_prim_passthrough()
            .prim_color(PRIM_WIRE)
            .state([word(0x2d, left << 12), right << 12 | 16])
            .triangle(Tri::flat().left_major().edges(0.0, 4.0).rows(0..4))
            .run();
        assert!(frame.write_ranges().is_empty());
        frame.assert_outside_untouched(0..0, 0..0);
    }
}

#[test]
fn raw_triangle_scissor_is_snapshotted_per_draw() {
    let frame = Rdp::new(8, 4)
        .cpu_raster_only()
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .state([word(0x2d, 0), 8 << 12 | 16])
        .triangle(Tri::flat().left_major().edges(0.0, 8.0).rows(0..1))
        .state([word(0x2d, 24 << 12), 32 << 12 | 16])
        .triangle(Tri::flat().left_major().edges(0.0, 8.0).rows(1..2))
        .run();
    assert_eq!(frame.write_ranges(), [(TARGET_ADDRESS, 4), (TARGET_ADDRESS + 28, 4)]);
    frame.assert_pixel(0, 0, PRIM_RGBA16);
    frame.assert_pixel(7, 1, PRIM_RGBA16);
}

/// **The harness agrees with the pipeline the ROM path drives.**
///
/// The pinned test's hand-derived footprint, re-derived here from the wire
/// rather than copied from the code under test:
///   yh = 0, yl = 3<<2 = 12 (S11.2) -> rows 0, 1, 2
///   left edge  x = 2.0 -> x0 = ceil(2 - 7/8) = 2
///   right edge x = 6.0 -> x1 = ceil(6 - 1/8) = 6
/// So each row writes pixels 2..6 = 4 pixels = 8 bytes, at
/// 0x2000 + (16y + 2)*2 -> 0x2004, 0x2024, 0x2044.
///
/// If this disagrees with the pinned test, the harness is wrong.
#[test]
fn the_harness_reproduces_the_pinned_flat_triangles_guest_bytes() {
    let frame = pinned_flat_frame();

    assert_eq!(
        frame.write_ranges(),
        vec![(0x2004, 8), (0x2024, 8), (0x2044, 8)],
        "one 8-byte CompletedWrite per covered scanline, at the hand-derived addresses"
    );

    for y in 0..3 {
        for x in 2..6 {
            frame.assert_pixel(x, y, PRIM_RGBA16);
        }
    }
}

/// Each committed write's digest is the digest of four primitive-coloured
/// RGBA16 pixels -- the same derivation `copy_committed_guest_writes` re-runs
/// over the payload before writing a byte into guest RDRAM. A digest match is
/// therefore a statement about what lands in RDRAM, not about what the backend
/// recorded.
#[test]
fn the_harness_frames_writes_carry_the_digest_of_the_hand_derived_pixels() {
    let frame = pinned_flat_frame();
    let expected_row: Vec<u8> = PRIM_RGBA16.to_be_bytes().repeat(4);
    for (index, write) in frame.writes().iter().enumerate() {
        let expected = CompletedWrite::try_from_bytes(write.access(), &expected_row)
            .expect("eight bytes match the declared eight-byte access");
        assert_eq!(
            write.content(),
            expected.content(),
            "row {index}'s committed digest"
        );
    }
}

/// The triangle composes INTO the cleared buffer rather than replacing it.
///
/// The failure mode this catches is a triangle whose full-extent output is a
/// fresh buffer, which would blank every pixel the clear wrote.
#[test]
fn the_harness_leaves_every_pixel_outside_the_triangle_at_the_clear_colour() {
    pinned_flat_frame().assert_outside_untouched(2..6, 0..3);
}

// ---------------------------------------------------------------------------
// The Tri:: geometry builder states edge cases instead of searching for them
// ---------------------------------------------------------------------------

/// **A subpixel edge position is STATED, and it moves the covered span.**
///
/// The RDP's left-edge rule is `x0 = ceil(x - 7/8)`, derived from the wire,
/// not from the raster. So for a left edge swept across one pixel:
///   x = 2.000 -> ceil(1.125) = 2
///   x = 2.125 -> ceil(1.250) = 2
///   x = 2.875 -> ceil(2.000) = 2
///   x = 2.900 -> ceil(2.025) = 3
/// The first covered column therefore stays 2 until the edge passes 2.875.
///
/// Finding this boundary previously took a throwaway Python search, twice.
#[test]
fn a_stated_subpixel_left_edge_moves_the_first_covered_column_at_seven_eighths() {
    for (left_x, expected_first_column) in [(2.0, 2u32), (2.125, 2), (2.875, 2), (2.9, 3), (3.0, 3)]
    {
        let frame = Rdp::new(16, 8)
            .cycle(CycleType::One)
            .other_mode_low(1 << 3) // AA_EN admits every covered sample.
            .combine_prim_passthrough()
            .prim_color(PRIM_WIRE)
            .triangle(Tri::flat().left_major().edges(left_x, 6.0).rows(0..1))
            .run();

        // Partial edge coverage can legitimately blend to a value other than
        // the full-coverage primitive color. This test owns geometry, so a
        // covered pixel is any pixel the draw changed from the clear value.
        let first_covered = (0..16)
            .find(|&x| frame.pixel(x, 0) != CLEAR_COLOR_RGBA16)
            .unwrap_or_else(|| panic!("left edge {left_x} covered no pixel at all"));
        assert_eq!(
            first_covered, expected_first_column,
            "left edge at {left_x} px must first cover column {expected_first_column}"
        );
    }
}

/// The same, for the right edge's own `ceil(x - 1/8)` rule:
///   x = 6.000 -> ceil(5.875) = 6 -> last covered column 5
///   x = 6.125 -> ceil(6.000) = 6 -> last covered column 5
///   x = 6.200 -> ceil(6.075) = 7 -> last covered column 6
#[test]
fn a_stated_subpixel_right_edge_moves_the_last_covered_column_at_one_eighth() {
    for (right_x, expected_last_column) in [(6.0, 5u32), (6.125, 5), (6.2, 6), (7.0, 6)] {
        let frame = Rdp::new(16, 8)
            .cycle(CycleType::One)
            .combine_prim_passthrough()
            .prim_color(PRIM_WIRE)
            .triangle(Tri::flat().left_major().edges(2.0, right_x).rows(0..1))
            .run();

        let last_covered = (0..16)
            .rfind(|&x| frame.pixel(x, 0) != CLEAR_COLOR_RGBA16)
            .unwrap_or_else(|| panic!("right edge {right_x} covered no pixel at all"));
        assert_eq!(
            last_covered, expected_last_column,
            "right edge at {right_x} px must last cover column {expected_last_column}"
        );
    }
}

/// `rows()` names the covered scanlines directly, and the raster's `y < yl`
/// bound means a `rows(1..3)` triangle covers rows 1 and 2 and leaves row 0
/// and row 3 at the clear colour.
#[test]
fn stated_rows_bound_the_covered_scanlines_at_both_ends() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(1..3))
        .run();

    assert_eq!(frame.write_ranges().len(), 2, "two covered scanlines");
    frame.assert_pixel(3, 0, CLEAR_COLOR_RGBA16);
    frame.assert_pixel(3, 1, PRIM_RGBA16);
    frame.assert_pixel(3, 2, PRIM_RGBA16);
    frame.assert_pixel(3, 3, CLEAR_COLOR_RGBA16);
}

/// A sloped edge is stated in pixels per scanline, and each row's covered span
/// shifts by that slope. Left edge 2.0 sliding right by 1 px per scanline:
///   row 0: ceil(2 - 7/8) = 2
///   row 1: ceil(3 - 7/8) = 3
///   row 2: ceil(4 - 7/8) = 4
#[test]
fn a_stated_edge_slope_shifts_each_rows_covered_span() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(
            Tri::flat()
                .left_major()
                .edges(2.0, 8.0)
                .slopes(1.0, 0.0)
                .rows(0..3),
        )
        .run();

    for (row, expected_first) in [(0u32, 2u32), (1, 3), (2, 4)] {
        let first_covered = (0..16)
            .find(|&x| frame.pixel(x, row) == PRIM_RGBA16)
            .unwrap();
        assert_eq!(
            first_covered, expected_first,
            "row {row}'s first covered column under a 1 px/scanline left slope"
        );
    }
}

/// `px_frac` is exact for the eighths the edge rules are defined on, and
/// rounds to nearest rather than truncating -- a truncating conversion would
/// place a stated 0.75 px edge one ULP low, which is precisely the kind of
/// off-by-one the builder exists to remove.
#[test]
fn stated_pixel_coordinates_convert_exactly_at_the_eighths() {
    assert_eq!(px_frac(0.0), 0);
    assert_eq!(px_frac(1.0), 65536);
    assert_eq!(px_frac(0.75), 49152);
    assert_eq!(px_frac(0.125), 8192);
    assert_eq!(px_frac(-1.5), -98304);
}

/// **The conversion rounds to nearest; it does not truncate.**
///
/// Every value above is an exact binary fraction, where rounding and
/// truncation AGREE -- so on its own that test cannot tell the two apart, and
/// a truncating `px_frac` survived it. (Found by mutation, and exactly the
/// class of gap this builder exists to close: a fixture that samples only
/// points where the correct and incorrect answers coincide.)
///
/// 0.1 px is not representable in binary: 0.1 * 65536 = 6553.6, which rounds
/// to 6554 and truncates to 6553. Negative values are the case where
/// truncation is not merely off by one but off in the WRONG DIRECTION --
/// `as i32` truncates toward zero, so -0.1 px would become -6553, one ULP
/// *right* of where it was stated.
#[test]
fn stated_pixel_coordinates_round_to_nearest_rather_than_truncating() {
    assert_eq!(px_frac(0.1), 6554, "0.1 px rounds up, not down to 6553");
    assert_eq!(
        px_frac(-0.1),
        -6554,
        "-0.1 px rounds away from zero, not toward it"
    );
    assert_eq!(px_frac(2.7), 176947, "2.7 px = 176946.6 rounds to 176947");
}

// ---------------------------------------------------------------------------
// Refusal enumeration
// ---------------------------------------------------------------------------
//
// A variant nothing can reach is either dead code or an untested guard, and
// today nobody can tell which. These tests drive the harness at each refusal
// the raw-triangle path can actually fire and assert the NAMED variant comes
// back -- keyed on the error's own text rather than a `to_string()` of the
// whole chain, so a reworded sibling variant cannot satisfy the assertion.
//
// The raw-triangle executor shares `TexrectExecutionError` with the texrect
// path (`targets/raw_triangle.rs` returns it directly); it has no enum of its
// own. So the honest enumeration is over that type, split into the variants
// this seam can reach and the ones it structurally cannot.

/// **A fill-cycle triangle draws nothing, and does so WITHOUT a named
/// refusal.** This is the enumeration's first real finding.
///
/// `plan_raw_triangle` returns early on `CycleType::Fill` (raw_dpc/mod.rs:
/// "Refused by declaring nothing rather than drawn as an approximation"), so
/// the triangle declares no rows, the executor is never reached, and
/// `TexrectExecutionError::UnsupportedCycleType`'s fill arm is unreachable
/// from this seam. The command is dropped silently at decode instead.
///
/// That is a deliberate, documented choice -- but it means "fill-cycle
/// triangle" is indistinguishable from "triangle that covered no pixels" at
/// every layer above the planner. Pinned here so a future change that starts
/// declaring rows for fill-cycle triangles, or that adds a named refusal, is
/// a visible behaviour change rather than a quiet one.
#[test]
fn a_fill_cycle_triangle_silently_declares_nothing_rather_than_refusing_by_name() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::Fill)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3))
        .run();

    assert!(
        frame.write_ranges().is_empty(),
        "a fill-cycle triangle declares no write at all, got {:?}",
        frame.write_ranges()
    );
    // And the target still holds the clear, untouched.
    frame.assert_outside_untouched(0..0, 0..0);
}

/// Copy cycle takes the same silent path: the planner is not gated on copy,
/// but the executor's copy arm refuses -- and because the planner DID declare
/// rows, the refusal surfaces as a named error rather than a no-op.
///
/// This asymmetry between fill and copy is exactly what an enumeration is for:
/// two neighbouring cycle types, two different failure shapes.
#[test]
fn the_harness_reaches_unsupported_cycle_type_for_a_copy_cycle_triangle() {
    let refusal = Rdp::new(16, 8)
        .cycle(CycleType::Copy)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3))
        .try_run()
        .expect_err("a copy-cycle raw triangle is refused by the executor");
    assert!(
        refusal.message().contains("UnsupportedCycleType") || refusal.message().contains("Copy"),
        "expected a named cycle-type refusal, got: {}",
        refusal.message()
    );
}

/// An UNSHADED triangle whose combiner reads `Shade` draws zero shade. The
/// command carries no shade coefficient words, so it follows the texture
/// rectangle's zero-shade rule rather than refusing the whole task.
#[test]
fn the_harness_draws_zero_shade_on_an_unshaded_triangle() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_shade_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3))
        .run();
    let covered = frame.pixel(3, 1);
    assert_ne!(covered, CLEAR_COLOR_RGBA16, "the triangle must draw");
    assert_eq!(covered >> 1, 0, "zero shade has zero RGB, got {covered:#06x}");
}

/// **An untextured triangle whose combiner reads `Texel0` samples its tile at
/// S = T = 0.** Its command carries no texture coefficients, and an attribute
/// without coefficients interpolates as zero, as an unshaded triangle's shade
/// does. Every covered pixel is the tile's first texel; the passthrough reads
/// `Texel0` in both colour D and alpha D.
///
/// FAILS BEFORE: admission refused the program with `UnsupportedColorInput`
/// (`Texel0`), which panicked the raw-DPC task batch.
#[test]
fn an_untextured_triangle_reading_texel0_samples_its_tile_at_the_origin() {
    let frame = four_texel_frame(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3));
    for y in 0..3 {
        for x in 2..6 {
            frame.assert_pixel(x, y, TEXELS[0]);
        }
    }
    frame.assert_outside_untouched(2..6, 0..3);
}

/// Under texture perspective the untextured triangle's W is zero as well, and
/// 0/0 has no quotient, so S = T = 0 are sampled undivided: the same texel 0.
///
/// FAILS BEFORE: the same `UnsupportedColorInput` refusal.
#[test]
fn an_untextured_triangle_under_perspective_samples_its_tile_undivided() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .texture_perspective()
        .combine_texel_passthrough()
        .texture(0, 4, 1, TEXELS.to_vec())
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3))
        .run();
    for y in 0..3 {
        for x in 2..6 {
            frame.assert_pixel(x, y, TEXELS[0]);
        }
    }
    frame.assert_outside_untouched(2..6, 0..3);
}

/// An untextured triangle reading `Texel0` from a tile nothing ever set reads
/// power-on state: the all-zero tile over never-loaded TMEM, so texel zero.
///
/// The production CPU raster; the diagnostic GPU triangle pipeline binds no
/// tile there and reports `NO_TILE_BINDING`.
///
/// FAILS BEFORE: refused by name ("no SetTile/SetTileSize staged").
#[test]
fn an_untextured_triangle_reading_an_unset_tile_samples_power_on_zero() {
    let frame = Rdp::new(16, 8)
        .cpu_raster_only()
        .cycle(CycleType::One)
        .combine_texel_passthrough()
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3))
        .try_run()
        .expect("an unset tile reads power-on state");
    // Black from the zero texel; the low bit is the pixel's full coverage.
    for y in 0..3 {
        for x in 2..6 {
            frame.assert_pixel(x, y, 0x0001);
        }
    }
    frame.assert_outside_untouched(2..6, 0..3);
}

/// A combiner input the raw-triangle seam cannot supply still reaches
/// `UnsupportedColorInput`: `LOD_FRACTION` in colour C with no per-pixel LOD
/// stage.
#[test]
fn the_harness_reaches_unsupported_color_input_for_lod_fraction_without_a_lod_stage() {
    let refusal = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine(crate::wire_words::combine_wire(
            [D_SLOT_PRIMITIVE, 8, 13, D_SLOT_PRIMITIVE],
            [7, 7, 7, D_SLOT_PRIMITIVE],
        ))
        .prim_color(PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3))
        .try_run()
        .expect_err("LOD_FRACTION has no source without a LOD stage");
    assert!(
        refusal.message().contains("color inputs") && refusal.message().contains("LodFraction"),
        "expected a named combiner-input refusal, got: {}",
        refusal.message()
    );
}

/// `(PRIMITIVE - K4) * K5 + 0` in colour, `PRIMITIVE` in alpha.
const K4_K5_PROGRAM: ([u32; 4], [u32; 4]) = ([D_SLOT_PRIMITIVE, 7, 15, 7], [7, 7, 7, D_SLOT_PRIMITIVE]);

fn upper_triangle() -> Tri {
    Tri::flat().left_major().edges(2.0, 6.0).rows(0..3)
}

fn lower_triangle() -> Tri {
    Tri::flat().left_major().edges(2.0, 6.0).rows(4..7)
}

/// **`K4` and `K5` read the `SetConvert` current at each draw.**
///
/// Prim 208 with K5 = 128 (one half): K4 = 40 gives 84, and K4 = -40 (a
/// negative nine-bit field) gives 124. The second `SetConvert` sits between
/// the two triangles, so the first draw must not see it. The expected frame
/// draws the same triangles with those two primitive colours passed through.
#[test]
fn k4_and_k5_read_the_set_convert_current_at_each_draw() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine(crate::wire_words::combine_wire(K4_K5_PROGRAM.0, K4_K5_PROGRAM.1))
        .prim_color(0xD0D0_D0FF)
        .state(crate::wire_words::set_convert([0, 0, 0, 0, 40, 128]))
        .triangle(upper_triangle())
        .state(crate::wire_words::set_convert([0, 0, 0, 0, -40, 128]))
        .triangle(lower_triangle())
        .run();
    let expected = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .state(set_prim_color(0, 0, 0x5454_54FF))
        .triangle(upper_triangle())
        .state(set_prim_color(0, 0, 0x7C7C_7CFF))
        .triangle(lower_triangle())
        .run();
    assert_ne!(frame.pixel(3, 1), frame.pixel(3, 5));
    assert_eq!(frame.bytes, expected.bytes);
}

/// `(NOISE - 0) * PRIMITIVE + 0` in colour, `ONE` in alpha: with a white
/// primitive, each pixel is its fragment's noise byte.
const NOISE_PROGRAM: ([u32; 4], [u32; 4]) = ([7, 8, D_SLOT_PRIMITIVE, 7], [7, 7, 7, 6]);

// The clear publishes generation 1. The first draw in the next packet
// has index zero and writes generation 2 (production/convert.rs).
const FIRST_DRAW: crate::targets::FragmentNoise =
    crate::targets::FragmentNoise::seeded(1 << 32).salted(2);
const FIRST_FILL: crate::targets::FragmentNoise =
    crate::targets::FragmentNoise::seeded(2 << 32).salted(2);

fn noise_gray(byte: u8) -> u16 {
    let five = u16::from(byte >> 3);
    (five << 11) | (five << 6) | (five << 1) | 1
}

fn assert_noise_frame(frame: &Frame, covered: &Frame, noise: crate::targets::FragmentNoise) {
    let drawn: Vec<(u32, u32)> = (0..frame.height)
        .flat_map(|y| (0..frame.width).map(move |x| (x, y)))
        .filter(|&(x, y)| covered.pixel(x, y) == 0xffff)
        .collect();
    assert!(drawn.len() >= 8, "the reference draw covered {drawn:?}");
    let distinct: std::collections::BTreeSet<u16> =
        drawn.iter().map(|&(x, y)| frame.pixel(x, y)).collect();
    assert!(distinct.len() > 2, "noise must vary per pixel, got {distinct:?}");
    for (x, y) in drawn {
        assert_eq!(frame.pixel(x, y), noise_gray(noise.byte(x, y)), "at ({x}, {y})");
    }
}

/// **A triangle reading `NOISE` draws the per-fragment noise policy.** It
/// used to be refused by name; the GPU lowering still declines it, so the
/// CPU executor draws it.
#[test]
fn a_triangle_reading_noise_draws_the_per_fragment_policy() {
    let draw = |combine| {
        Rdp::new(16, 8)
            .cycle(CycleType::One)
            .dither_disabled()
            .combine(combine)
            .prim_color(0xFFFF_FFFF)
            .triangle(Tri::flat().left_major().edges(2.0, 12.0).rows(0..6))
    };
    let frame = draw(crate::wire_words::combine_wire(NOISE_PROGRAM.0, NOISE_PROGRAM.1)).run();
    let covered = draw(crate::wire_words::passthrough_combine(D_SLOT_PRIMITIVE)).run();
    assert_noise_frame(&frame, &covered, FIRST_DRAW);
    let again = draw(crate::wire_words::combine_wire(NOISE_PROGRAM.0, NOISE_PROGRAM.1)).run();
    assert_eq!(frame.bytes, again.bytes, "the policy is deterministic");
}

/// **A texture rectangle reading `NOISE` draws the same policy.**
#[test]
fn a_texture_rectangle_reading_noise_draws_the_per_fragment_policy() {
    let draw = |combine| {
        Rdp::new(16, 8)
            .cycle(CycleType::One)
            .dither_disabled()
            .combine(combine)
            .prim_color(0xFFFF_FFFF)
            .texrect(0, 2, 1, 12, 6)
    };
    let frame = draw(crate::wire_words::combine_wire(NOISE_PROGRAM.0, NOISE_PROGRAM.1)).run();
    let covered = draw(crate::wire_words::passthrough_combine(D_SLOT_PRIMITIVE)).run();
    assert_noise_frame(&frame, &covered, FIRST_DRAW);
}

/// **Two `NOISE` draws in one packet get different patterns.** They share
/// the packet's target generation, so the draw's command ordinal must reach
/// the seed: the later of two overlapping texrects must not repeat the
/// first's bytes.
#[test]
fn two_noise_draws_in_one_packet_draw_different_patterns() {
    let noise = crate::wire_words::combine_wire(NOISE_PROGRAM.0, NOISE_PROGRAM.1);
    let draw = |count| {
        (0..count).fold(
            Rdp::new(16, 8)
                .cycle(CycleType::One)
                .dither_disabled()
                .combine(noise)
                .prim_color(0xFFFF_FFFF),
            |rdp, _| rdp.texrect(0, 2, 1, 12, 6),
        )
    };
    let once = draw(1).run();
    let twice = draw(2).run();
    assert_ne!(once.bytes, twice.bytes);
}

/// **A combined `FillRectangle` reading `NOISE` draws the same policy**,
/// per pixel, though every other input of a fill is constant.
#[test]
fn a_combined_fill_reading_noise_draws_the_per_fragment_policy() {
    let draw = |combine| {
        Rdp::new(16, 8)
            .cycle(CycleType::One)
            .dither_disabled()
            .combine(combine)
            .prim_color(0xFFFF_FFFF)
            .fill_rect(2, 1, 12, 6)
    };
    let frame = draw(crate::wire_words::combine_wire(NOISE_PROGRAM.0, NOISE_PROGRAM.1)).run();
    let covered = draw(crate::wire_words::passthrough_combine(D_SLOT_PRIMITIVE)).run();
    assert_noise_frame(&frame, &covered, FIRST_FILL);
}

/// **A combined `FillRectangle` reading `TEXEL1` reads the zero texel**, the
/// same one its `TEXEL0` reads: the command carries no texture coordinates
/// for either tile. `(PRIMITIVE - 0) * TEXELn + 0` with a white primitive is
/// the texel itself, so the fill draws black for n = 0 and n = 1.
#[test]
fn a_combined_fill_reading_texel1_reads_the_same_zero_texel_as_texel0() {
    let draw = |texel_selector| {
        Rdp::new(16, 8)
            .cycle(CycleType::One)
            .dither_disabled()
            .combine(crate::wire_words::combine_wire(
                [D_SLOT_PRIMITIVE, 8, texel_selector, 7],
                [7, 7, 7, 6],
            ))
            .prim_color(0xFFFF_FFFF)
            .fill_rect(2, 1, 12, 6)
    };
    let texel1 = draw(2).try_run().expect("a combined fill reading TEXEL1 is admitted");
    let texel0 = draw(1).run();
    assert_eq!(texel1.bytes, texel0.bytes);
    assert_eq!(texel1.pixel(5, 3), 0x0001, "white PRIMITIVE * the zero texel");
}

/// Alpha A is observable through the 0x80 threshold. A zero texel fails
/// it, leaving the clear intact, while ONE passes and draws the primitive.
#[test]
fn combined_fill_texel1_alpha_is_zero() {
    let fill = |alpha_a| {
        Rdp::new(16, 8)
            .cycle(CycleType::One)
            .dither_disabled()
            .other_mode_low(1)
            .combine(crate::wire_words::combine_wire(
                [8, 8, 16, D_SLOT_PRIMITIVE],
                [alpha_a, 7, 3, 7],
            ))
            .prim_color(0xF808_F0FF)
            .state([0x3900_0000, 0x80]) // SetBlendColor
            .fill_rect(2, 1, 12, 6)
            .run()
    };
    let texel1 = fill(2);
    assert_eq!(texel1.bytes, fill(7).bytes);
    assert_eq!(texel1.pixel(5, 3), CLEAR_COLOR_RGBA16);
    assert_ne!(fill(6).pixel(5, 3), CLEAR_COLOR_RGBA16);
}

/// [`NOISE_PROGRAM`]'s colour with `PRIMITIVE` alpha: under `G_AC_DITHER`
/// a fragment writes its noise byte as gray iff the primitive alpha beats
/// that same byte.
const DITHER_PROGRAM: ([u32; 4], [u32; 4]) = (NOISE_PROGRAM.0, [7, 7, 7, D_SLOT_PRIMITIVE]);

fn assert_alpha_compare_dither(
    primitive: impl Fn(Rdp) -> Rdp,
    noise: crate::targets::FragmentNoise,
) {
    let draw = |mode, combine, alpha: u8| {
        primitive(
            Rdp::new(16, 8)
                .cycle(CycleType::One)
                .dither_disabled()
                .other_mode_low(mode)
                .cpu_raster_only()
                .combine(combine)
                .prim_color(0xffff_ff00 | u32::from(alpha)),
        )
        .run()
    };
    let white = crate::wire_words::passthrough_combine(D_SLOT_PRIMITIVE);
    let gray = crate::wire_words::combine_wire(DITHER_PROGRAM.0, DITHER_PROGRAM.1);
    let control = draw(0, white, 128);
    let plain = draw(3, white, 128);
    let shared = draw(3, gray, 128);
    let transparent = draw(3, white, 0);
    let mut passes = 0;
    let mut rejects = 0;
    for y in 0..control.height {
        for x in 0..control.width {
            let covered = control.pixel(x, y) == 0xffff;
            let byte = noise.byte(x, y);
            let pass = covered && 128 * 256 > u32::from(byte) * 255;
            passes += usize::from(pass);
            rejects += usize::from(covered && !pass);
            assert_eq!(transparent.pixel(x, y), CLEAR_COLOR_RGBA16);
            assert_eq!(
                plain.pixel(x, y),
                if pass { 0xffff } else { CLEAR_COLOR_RGBA16 },
                "PRIMITIVE at ({x}, {y}), byte {byte}",
            );
            assert_eq!(
                shared.pixel(x, y),
                if pass { noise_gray(byte) } else { CLEAR_COLOR_RGBA16 },
                "NOISE at ({x}, {y}), byte {byte}",
            );
        }
    }
    assert!(passes > 2 && rejects > 2, "{passes} passes and {rejects} rejects");
    assert_eq!(plain.bytes, draw(3, white, 128).bytes);
}

/// **A triangle under `G_AC_DITHER` compares alpha against the per-fragment
/// noise byte.** The plan collector used to panic on it.
#[test]
fn a_triangle_under_alpha_compare_dither_passes_where_alpha_beats_the_noise_byte() {
    assert_alpha_compare_dither(
        |rdp| rdp.triangle(Tri::flat().left_major().edges(2.0, 12.0).rows(0..6)),
        FIRST_DRAW,
    );
}

/// **A texture rectangle samples the byte at its screen position**, not
/// its draw-relative one: this rectangle does not start at the origin.
#[test]
fn a_texture_rectangle_under_alpha_compare_dither_samples_screen_positions() {
    assert_alpha_compare_dither(|rdp| rdp.texrect(0, 2, 1, 12, 6), FIRST_DRAW);
}

/// **A combined `FillRectangle` under `G_AC_DITHER`** draws the same policy.
#[test]
fn a_combined_fill_under_alpha_compare_dither_passes_where_alpha_beats_the_noise_byte() {
    assert_alpha_compare_dither(|rdp| rdp.fill_rect(2, 1, 12, 6), FIRST_FILL);
}

/// **The GPU triangle pipeline still refuses `G_AC_DITHER` by name**: it
/// has no noise feed, and its draw is diagnostic only. With no adapter the
/// harness disables that draw, so this end-to-end check needs a host GPU;
/// `geometry_admission_refuses_alpha_compare_dither_by_name_without_an_adapter`
/// covers the same refusal adapterless.
#[cfg(feature = "host-gpu-tests")]
#[test]
fn the_diagnostic_gpu_triangle_draw_refuses_alpha_compare_dither_by_name() {
    let refusal = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .other_mode_low(3)
        .combine_prim_passthrough()
        .prim_color(0xFFFF_FF80)
        .triangle(upper_triangle())
        .try_run()
        .expect_err("the diagnostic GPU draw has no G_AC_DITHER feed");
    assert!(refusal.message().contains("selects G_AC_DITHER"), "{}", refusal.message());
}

const NOISE_CENSUS_CHILD: &str = "FN64_POWER_ON_CENSUS_CHILD";

/// Child half of `noise_and_fill_texel_reads_count_unmodeled_diags` (the
/// census is process-global, so it runs alone in its own process).
#[test]
fn noise_census_child() {
    if !crate::diag_env::diag_env_present(NOISE_CENSUS_CHILD) {
        return;
    }
    fn64_diag::arm();
    Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine(crate::wire_words::combine_wire(NOISE_PROGRAM.0, NOISE_PROGRAM.1))
        .prim_color(0xFFFF_FFFF)
        .cpu_raster_only()
        .triangle(upper_triangle())
        .run();
    Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine(crate::wire_words::combine_wire([D_SLOT_PRIMITIVE, 8, 2, 6], [7, 7, 7, 6]))
        .fill_rect(2, 1, 12, 6)
        // An empty second fill never reads the texel.
        .fill_rect(12, 1, 2, 6)
        .run();
    Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .fill_rect(2, 1, 12, 6)
        .run();
    let shade = || {
        Rdp::new(16, 8)
            .cycle(CycleType::One)
            .other_mode_low((2 << 26) | (3 << 18)) // A = Shade, B = Zero
            .combine_prim_passthrough()
            .prim_color(PRIM_WIRE)
    };
    shade().fill_rect(2, 1, 12, 6).fill_rect(12, 1, 2, 6).run();
    shade().texrect(0, 2, 1, 12, 6).texrect(0, 12, 1, 2, 6).run();
    Rdp::new(16, 8)
        .cycle(CycleType::One)
        .other_mode_low(3)
        .cpu_raster_only()
        .combine_prim_passthrough()
        .prim_color(0xFFFF_FF80)
        .triangle(upper_triangle())
        .run();
    for entry in fn64_diag::snapshot() {
        println!("\nCENSUS {:?} {} {}", entry.kind, entry.id, entry.count);
    }
}

/// Count noise, fill texel, rectangle shade alpha and dither policies
/// independently. Empty rectangles contribute no texel or shade reads.
#[test]
fn noise_and_fill_texel_reads_count_unmodeled_diags() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "rdp_harness::tests::noise_census_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(NOISE_CENSUS_CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("\nCENSUS Unmodeled rdp.combiner_noise_policy 1\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\nCENSUS Unmodeled rdp.fill_rect_texel_zero 1\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\nCENSUS Unmodeled rdp.rectangle_shade_alpha_zero 2\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\nCENSUS Unmodeled rdp.alpha_compare_dither_policy 1\n"),
        "{stdout}"
    );
}

/// **A program reading `K5` before any `SetConvert` reads power-on zero.**
#[test]
fn k5_before_any_set_convert_reads_power_on_zero() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine(crate::wire_words::combine_wire(
            [D_SLOT_PRIMITIVE, 8, 15, 7],
            [7, 7, 7, D_SLOT_PRIMITIVE],
        ))
        .prim_color(0xC8C8_C8FF)
        .triangle(upper_triangle())
        .run();
    let expected = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(0x0000_00FF)
        .triangle(upper_triangle())
        .run();
    assert_eq!(frame.bytes, expected.bytes);
}

/// **A texture rectangle's `KEY_CENTER`/`KEY_SCALE` take red from `SetKeyR`
/// and green/blue from `SetKeyGB`.**
///
/// `(PRIMITIVE - KEY_CENTER) * KEY_SCALE`, prim 212, centers (40, 16, 0),
/// scales 255 (one): (172, 196, 212).
#[test]
fn a_texrects_key_center_and_scale_assemble_set_key_r_and_set_key_gb() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine(crate::wire_words::combine_wire(
            [D_SLOT_PRIMITIVE, 6, 6, 7],
            [7, 7, 7, D_SLOT_PRIMITIVE],
        ))
        .prim_color(0xD4D4_D4FF)
        .state(crate::wire_words::set_key_r(0, 40, 255))
        .state(crate::wire_words::set_key_gb([0, 0], [16, 0], [255, 255]))
        .texrect(0, 8, 2, 12, 6)
        .run();
    let expected = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(0xACC4_D4FF)
        .texrect(0, 8, 2, 12, 6)
        .run();
    assert_ne!(frame.pixel(9, 3), frame.pixel(0, 0));
    assert_eq!(frame.bytes, expected.bytes);
}

/// **Every `TexrectExecutionError` variant is accounted for.**
///
/// This is the test the design doc asks for: iterate the variants and state,
/// for each, whether this seam can reach it. Compare names directly with
/// the enum declaration so additions and removals both surface. A variant that
/// is neither reachable nor explained is exactly the "dead code or untested
/// guard" ambiguity this test removes.
#[test]
fn every_texrect_execution_error_variant_is_classified_as_reachable_or_not() {
    /// Variants the raw-triangle harness reaches, each with the test above
    /// that drives it.
    const REACHED_BY_THIS_HARNESS: &[&str] = &[
        "UnsupportedCycleType",  // copy cycle; fill never reaches the executor
        "UnsupportedColorInput", // LOD_FRACTION without a per-pixel LOD stage
    ];

    /// Variants this seam structurally cannot reach, each with the reason.
    /// Every one of these is a guard owned by the TEXRECT path or by a stage
    /// the raw-triangle executor does not run -- not dead code, but not this
    /// harness's to cover either.
    const UNREACHABLE_FROM_THE_RAW_TRIANGLE_SEAM: &[(&str, &str)] = &[
        ("UnsupportedAlphaInput", "same guard as the colour input; the colour slot refuses first for every program this seam can state"),
        ("NoDeclaredRows", "the decoder only routes a triangle here once it has declared rows"),
        ("EmptyViewport", "texrect-only: a raw triangle carries no viewport"),
        ("NonIntegralTexcoord", "texture-only: an untextured triangle has no texcoords"),
        ("TexcoordOutOfRange", "texture-only"),
        ("OutsideTarget", "the decoder and raster share scissored spans clipped to resident pixels"),
        ("MissingResidentBytes", "the harness always publishes a clear first, so the target is always resident"),
        ("MissingSeedBytes", "the harness always publishes a clear first, so the target is always resident and never brand-new"),
        ("Sample", "texture-only"),
        ("NoiseThresholdUnavailable", "every executor the harness reaches supplies a G_AC_DITHER sample; only a stage set built with no noise feed refuses"),
        ("OrderedDitherAuthorityUnsettled", "requires an ordered-dither other-mode this harness does not stage"),
        ("UnsupportedBlendShadeAlpha", "requires a blend program reading shade alpha"),
        ("UnsupportedIntensityCopy", "raw triangles do not use the rectangle copy path"),
        ("ReservedTextureConvert", "requires a rectangle with a reserved texture-convert mode"),
        ("ReservedTextureDetail", "texture-only"),
        ("UnboundLodTile", "texture-only: requires a LOD tile"),
        ("ScissoredAway", "this fixture stages no scissor, so the target bounds apply"),
        ("TriangleTextureBindingDisagreesWithOpcode", "no fixture here stages a texture without texture planes, or the reverse"),
        ("TriangleRowCountDisagreesWithJournal", "a decoder/executor disagreement; unreachable while both call the SAME covered_rows with the same inputs"),
        ("TriangleRowRangeDisagreesWithJournal", "same: identical call, identical arguments"),
        ("TriangleAttributeSampleMissing", "requires a shaded triangle whose shade block is absent, which the wire opcode makes contradictory"),
        ("Target", "wraps TargetError; the harness's extents never overflow a pixel buffer"),
    ];

    let declared = include_str!("../targets/fragment/errors.rs")
        .split_once("pub enum TexrectExecutionError {")
        .unwrap()
        .1
        .lines()
        .take_while(|line| *line != "}")
        .filter_map(|line| line.strip_prefix("    "))
        .filter(|line| line.starts_with(char::is_uppercase))
        .map(|line| line.split([' ', '(', ',']).next().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    let classified = REACHED_BY_THIS_HARNESS
        .iter()
        .copied()
        .chain(UNREACHABLE_FROM_THE_RAW_TRIANGLE_SEAM.iter().map(|(name, _)| *name))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(classified, declared);

    // No variant may be claimed BOTH reachable and unreachable.
    for (unreachable, _) in UNREACHABLE_FROM_THE_RAW_TRIANGLE_SEAM {
        assert!(
            !REACHED_BY_THIS_HARNESS.contains(unreachable),
            "{unreachable} is classified both reachable and unreachable"
        );
    }

    // Every unreachable classification must carry a non-empty reason.
    for (variant, reason) in UNREACHABLE_FROM_THE_RAW_TRIANGLE_SEAM {
        assert!(
            !reason.is_empty(),
            "{variant} is classified unreachable with no reason given"
        );
    }
}

/// **YM is load-bearing: it is where the minor edge switches from XM to XL.**
///
/// Every fixture above parks XM on XL, so the crossover is invisible to them
/// and a `ym` that read the wrong scanline survived. Splitting the two edges
/// makes it observable, derived by hand from `row_span`:
///   XM = 4.0 governs sample rows below YM, XL = 8.0 governs rows at/after it.
/// With `rows(0..4)` and YM at line 2, rows 0 and 1 take XM and rows 2 and 3
/// take XL. Right-edge rule is `ceil(x - 1/8)`:
///   rows 0,1: ceil(4 - 1/8) = 4 -> last covered column 3
///   rows 2,3: ceil(8 - 1/8) = 8 -> last covered column 7
#[test]
fn the_minor_edge_switches_from_the_upper_to_the_lower_edge_at_ym() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(
            Tri::flat()
                .left_major()
                .edges(2.0, 8.0)
                .upper_right(4.0)
                .rows(0..4)
                .ym_row(2),
        )
        .run();

    for (row, expected_last) in [(0u32, 3u32), (1, 3), (2, 7), (3, 7)] {
        let last_covered = (0..16)
            .rfind(|&x| frame.pixel(x, row) == PRIM_RGBA16)
            .unwrap_or_else(|| panic!("row {row} covered no pixel"));
        assert_eq!(
            last_covered,
            expected_last,
            "row {row} must take the {} edge",
            if row < 2 { "upper (XM)" } else { "lower (XL)" }
        );
    }
}

/// **The runner names WHICH stage refused.**
///
/// Reporting a draw refusal as a clear refusal would misattribute every
/// failure the harness reports -- the operator would go looking at the wrong
/// packet. Keyed on the variant, not on the message text.
#[test]
fn a_draw_stage_refusal_is_reported_as_a_draw_refusal_not_a_clear_refusal() {
    let refusal = Rdp::new(16, 8)
        .cycle(CycleType::Copy)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3))
        .try_run()
        .expect_err("a copy-cycle triangle is refused");
    assert!(
        matches!(refusal, HarnessRefusal::Draw(_)),
        "the copy-cycle refusal comes from the DRAW packet; the clear is a plain \
         fill that always succeeds. Got: {refusal:?}"
    );
}

/// **`assert_outside_untouched` actually asserts.**
///
/// A version whose region test always matched would check nothing at all and
/// pass on every frame -- a green assertion that proves nothing, which is the
/// exact failure mode this harness exists to avoid. Driving it with a region
/// that does NOT cover the drawn pixels must fail.
#[test]
#[should_panic(expected = "outside the drawn region")]
fn assert_outside_untouched_fails_when_a_drawn_pixel_is_claimed_untouched() {
    // The triangle really covers columns 2..6 of rows 0..3. Claiming only
    // column 0 was drawn leaves those covered pixels inside the "untouched"
    // region, so the assertion must fire.
    pinned_flat_frame().assert_outside_untouched(0..1, 0..1);
}

/// **The default YM puts the whole triangle on the UPPER (XM) edge.**
///
/// `ym_row` is optional, and its default arm is load-bearing: with YM at
/// `y_end` no sample row reaches the crossover, so XM governs every row. A
/// default of `y_start` would put every row on XL instead -- invisible to any
/// fixture where XM and XL coincide, which is every other test here.
///
/// Derived by hand: XM = 4.0 and XL = 8.0 with the crossover left at its
/// default. Right-edge rule `ceil(4 - 1/8) = 4` -> last covered column 3, on
/// EVERY row. Were XL governing, it would be column 7.
#[test]
fn the_default_ym_leaves_every_row_on_the_upper_edge() {
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(
            Tri::flat()
                .left_major()
                .edges(2.0, 8.0)
                .upper_right(4.0)
                .rows(0..3),
        )
        .run();

    for row in 0..3 {
        let last_covered = (0..16)
            .rfind(|&x| frame.pixel(x, row) == PRIM_RGBA16)
            .unwrap_or_else(|| panic!("row {row} covered no pixel"));
        assert_eq!(
            last_covered, 3,
            "row {row} must take the upper (XM) edge at x = 4.0, not XL at 8.0"
        );
    }
}

/// **The committed write's stored byte count agrees with its declared range.**
///
/// `CompletedWrite::byte_count` is a stored field, not a projection of the
/// access's range, so the two can in principle disagree -- and a harness that
/// reported the range's length in place of the stored count would hide
/// exactly that disagreement. `copy_committed_guest_writes` trusts the stored
/// count when it copies into guest RDRAM, so a mismatch is a real hazard
/// rather than a bookkeeping detail.
///
/// Each of the three rows is 4 pixels of RGBA16 = 8 bytes, derived by hand.
#[test]
fn each_committed_writes_stored_byte_count_matches_its_declared_range_length() {
    let frame = pinned_flat_frame();
    for (index, write) in frame.writes().iter().enumerate() {
        let declared_len = match write.access().region() {
            fn64_render_ir::ResourceRegion::Rdram { range, .. } => range.len(),
            other => panic!("a render-target write must name an RDRAM range, got {other:?}"),
        };
        assert_eq!(
            write.byte_count(),
            declared_len,
            "row {index}: the stored byte count and the declared range disagree"
        );
        assert_eq!(write.byte_count(), 8, "row {index} is four RGBA16 pixels");
    }
}

// ---------------------------------------------------------------------------
// The texture rung: a raw triangle's texel reaches guest RDRAM
// ---------------------------------------------------------------------------

/// Four RGBA16 texels, each distinguishable from every other AND from the
/// clear colour, so a pixel that sampled the WRONG texel is as visible as one
/// that sampled none.
///
/// The alpha bit is 1 in all four: RGBA16's low bit is alpha, and a texel
/// combining to alpha 0 would be indistinguishable from a differently-coloured
/// one whose alpha happened to differ.
const TEXELS: [u16; 4] = [0xF801, 0x07C1, 0x003F, 0xFFFF];

/// **One texel of S, in the non-perspective plane's own units.**
///
/// MIT RT64's triangle UV scale (`gbi/rt64_gbi_rdp.cpp:506-509,535-537`)
/// and correction (`shaders/TextureSampler.hlsli:218-223`) give
/// `65536 * (16384 / 1024) * 2 = 2^21` plane units per texel.
///
/// **This was `2^26`, derived from the premise that `2^21` is the
/// plane->S10.5 divisor.** That premise was the `PLANE_TO_TEXEL` defect: the
/// `2^5` from S10.5 to texels was counted twice, once there and once in the
/// sampler. Both are corrected together; see `PLANE_TO_TEXEL`'s own doc for
/// the parity measurement that caught it.
const PLANE_PER_TEXEL: i32 = 1 << 21;

/// Half a texel in plane units, the offset every fixture's base carries.
///
/// **This is the anti-coincidence offset, and it is deliberate.** A sample
/// landing exactly on a texel boundary needs a FULL texel of error before the
/// sampled texel changes, so a boundary fixture cannot see a half-texel bug.
/// Sampling at the texel's midpoint means an error of half a texel in either
/// direction is visible.
const PLANE_HALF_TEXEL: i32 = PLANE_PER_TEXEL / 2;

/// A non-perspective textured triangle whose four covered columns sample the
/// four staged texels in order.
///
/// Everything here is hand-derived from the wire layout and the two cited
/// scale factors, never read back from the implementation:
///
///   * Geometry: left edge 2.0, right edge 6.0, rows 0..3 -- the SAME
///     footprint the pinned flat fixture uses, so a geometry regression shows
///     up as the already-pinned failure rather than as a texture one.
///   * `attribute_sample` picks Y row 1 (sample_y_eighth = 8y + 1) and X
///     column 1/8. For column x the X delta from the major (left) edge is
///     `(x - 2) * 2^16 + 2^13`.
///   * S plane: `dx = PLANE_PER_TEXEL`, so one pixel of X advance is one
///     texel of S. `base` cancels the 1/8-pixel first-subsample offset and
///     adds the half-texel anti-coincidence offset.
///   * `de = 0` so every row samples the same S -- three identical rows are
///     three independent readings of the same claim.
///   * T plane: constant at the half-texel offset, so every pixel reads row 0
///     of the 4x1 tile.
///
/// So column 2 -> texel 0, 3 -> 1, 4 -> 2, 5 -> 3.
fn non_perspective_texture_planes() -> ([i32; 4], [i32; 4], [i32; 4], [i32; 4]) {
    let s_base = PLANE_HALF_TEXEL - PLANE_PER_TEXEL / 8;
    let t_base = PLANE_HALF_TEXEL;
    // W is unread on the non-perspective path. Set to a value that would be
    // CATASTROPHIC if the perspective path ran by mistake -- 1, which would
    // divide S by 1 and then multiply by 1024, sending every coordinate off
    // the tile -- rather than to zero, which the `max(1)` rule would quietly
    // normalize into something plausible.
    let w_base = 1;
    (
        [s_base, t_base, w_base, 0],
        [PLANE_PER_TEXEL, 0, 0, 0],
        [0, 0, 0, 0],
        [0, 0, 0, 0],
    )
}

/// A 4x1 RGBA16 tile carrying [`TEXELS`], staged into tile 0.
fn four_texel_frame(triangle: Tri) -> Frame {
    Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_texel_passthrough()
        .texture(0, 4, 1, TEXELS.to_vec())
        .triangle(triangle)
        .run()
}

/// **The texture rung's headline claim: a textured raw triangle's sampled
/// texels reach guest RDRAM.**
///
/// FAILS BEFORE this lane: `raw_triangle_is_executable` refused every
/// textured triangle, so the packet declared no write at all and the harness
/// refused with the exact-journal guard. AFTER: four distinct texels land at
/// four distinct columns.
///
/// The assertion is per COLUMN and per texel, not "some pixel changed": a
/// triangle that sampled texel 0 everywhere -- which is exactly what the
/// missing `* 1024.0` produced on the real title screen -- would pass a
/// "something was drawn" check and fail this one.
#[test]
fn a_non_perspective_textured_triangles_texels_reach_guest_rdram() {
    let (value, dx, de, dy) = non_perspective_texture_planes();
    let frame = four_texel_frame(
        Tri::flat()
            .left_major()
            .edges(2.0, 6.0)
            .rows(0..3)
            .texture_planes(value, dx, de, dy),
    );

    for y in 0..3 {
        for (index, expected) in TEXELS.iter().enumerate() {
            frame.assert_pixel(2 + index as u32, y, *expected);
        }
    }
    frame.assert_outside_untouched(2..6, 0..3);
}

/// The committed guest writes carry the digest of the hand-derived texels --
/// so the claim is about bytes that reach RDRAM, not about a backend buffer.
///
/// `copy_committed_guest_writes` re-derives each digest from the payload
/// before writing a byte, so a digest match here is the same statement it
/// makes.
#[test]
fn a_textured_triangles_committed_writes_digest_the_sampled_texels() {
    let (value, dx, de, dy) = non_perspective_texture_planes();
    let frame = four_texel_frame(
        Tri::flat()
            .left_major()
            .edges(2.0, 6.0)
            .rows(0..3)
            .texture_planes(value, dx, de, dy),
    );

    let expected_row: Vec<u8> = TEXELS
        .iter()
        .flat_map(|texel| texel.to_be_bytes())
        .collect();
    assert_eq!(expected_row.len(), 8, "four RGBA16 texels are eight bytes");
    // **The write list is asserted before it is walked.** Measured: with the
    // admission predicate reverted this test PASSED, because the triangle
    // declared no write at all and the loop below had nothing to iterate. A
    // digest assertion over an empty list is vacuous green, which is exactly
    // the failure mode this file exists to make impossible.
    assert_eq!(
        frame.write_ranges(),
        vec![(0x2004, 8), (0x2024, 8), (0x2044, 8)],
        "one 8-byte write per covered scanline, at the same hand-derived \
         addresses the pinned flat fixture declares -- the footprint is a \
         function of the edges alone, so the texture block must not move it"
    );
    for (index, write) in frame.writes().iter().enumerate() {
        let expected = CompletedWrite::try_from_bytes(write.access(), &expected_row)
            .expect("eight bytes match the declared eight-byte access");
        assert_eq!(
            write.content(),
            expected.content(),
            "row {index}'s committed digest must be the digest of the four sampled texels"
        );
    }
}

/// A constant W for the perspective fixtures. `2^20`, chosen so that one
/// texel of S is `32 * W / 32768 = W / 1024 = 1024` -- a round number in
/// plane units that leaves every derived S comfortably inside `i32`.
const PERSPECTIVE_W: i32 = 1 << 20;

/// The S plane value that samples S10.5 coordinate `s10_5` at [`PERSPECTIVE_W`].
///
/// Inverts the cited perspective rule -- `s10_5 = (S / W) * 2^15` -- rather
/// than reading anything back from the implementation. These positive-W
/// fixtures isolate scale; the negative-W fixture below independently pins
/// the denominator's sign.
///
/// Pinned MIT RT64 scales the perspective quotient by 1024 texels
/// (`src/gbi/rt64_gbi_rdp.cpp:523-530`). In S10.5 that is 32768 raw
/// units. Keep this derivation independent of the renderer constant.
/// Everything these fixtures actually claim -- that the divide happens and
/// that the two paths differ -- is unchanged and still asserted; only the
/// constant the expectation is built from moved. Signed-W behavior is pinned
/// by the separate negative-W fixture below.
const fn perspective_s_for(s10_5: i32) -> i32 {
    s10_5 * (PERSPECTIVE_W / 32768)
}

/// The perspective twin of [`non_perspective_texture_planes`]: the same four
/// columns sampling the same four texels, through the `* 32768.0` path.
///
/// W is held CONSTANT across the triangle, so the divide is exact and the
/// expected texels are hand-computable. A varying W is a different claim (the
/// divide is per pixel) and belongs in its own fixture.
///
/// One texel of S is `32 * W / 32768 = W / 1024`, so `dx = W / 1024` advances
/// one texel per pixel of X, and the base cancels the 1/8-pixel
/// first-subsample offset and adds the half-texel anti-coincidence offset.
fn perspective_texture_planes() -> ([i32; 4], [i32; 4], [i32; 4], [i32; 4]) {
    let per_texel = PERSPECTIVE_W / 1024;
    let s_base = perspective_s_for(16) - per_texel / 8;
    let t_base = perspective_s_for(16);
    (
        [s_base, t_base, PERSPECTIVE_W, 0],
        [per_texel, 0, 0, 0],
        [0, 0, 0, 0],
        [0, 0, 0, 0],
    )
}

/// A scale of 1024 in raw S10.5 units collapses all four columns onto texel 0.
#[test]
fn a_perspective_textured_triangle_divides_by_w_and_scales_by_2_pow_15() {
    let (value, dx, de, dy) = perspective_texture_planes();
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .texture_perspective()
        .combine_texel_passthrough()
        .texture(0, 4, 1, TEXELS.to_vec())
        .triangle(
            Tri::flat()
                .left_major()
                .edges(2.0, 6.0)
                .rows(0..3)
                .texture_planes(value, dx, de, dy),
        )
        .run();

    for y in 0..3 {
        for (index, expected) in TEXELS.iter().enumerate() {
            frame.assert_pixel(2 + index as u32, y, *expected);
        }
    }
}

/// **The two paths are genuinely different, measured rather than assumed.**
///
/// The identical S/T/W planes, drawn once with `G_TP_PERSP` set and once
/// clear, must sample DIFFERENT texels. If they agreed, one of the two scale
/// factors would be unreachable and a mutant swapping them could survive
/// every other test in this file.
///
/// The planes are the perspective fixture's, whose W is `2^20`: through the
/// perspective path column 2 reads texel 0 (by construction), while through
/// `G_TP_NONE` the same S divides by `2^21` to a coordinate well inside
/// texel 0. So the DISTINGUISHING column is the last one, where perspective
/// reads texel 3 and non-perspective still reads texel 0.
#[test]
fn the_perspective_and_non_perspective_paths_sample_different_texels() {
    let (value, dx, de, dy) = perspective_texture_planes();
    let triangle = Tri::flat()
        .left_major()
        .edges(2.0, 6.0)
        .rows(0..3)
        .texture_planes(value, dx, de, dy);
    let frame_for = |perspective: bool| {
        let staged = Rdp::new(16, 8)
            .cycle(CycleType::One)
            .combine_texel_passthrough()
            .texture(0, 4, 1, TEXELS.to_vec())
            .triangle(triangle);
        if perspective {
            staged.texture_perspective()
        } else {
            staged
        }
        .run()
    };

    let perspective = frame_for(true);
    let none = frame_for(false);

    assert_eq!(
        perspective.pixel(5, 0),
        TEXELS[3],
        "the perspective path scales by 2^15, putting column 5 on texel 3"
    );
    assert_eq!(
        none.pixel(5, 0),
        TEXELS[0],
        "G_TP_NONE divides the same plane by 2^21, leaving column 5 inside texel 0"
    );
    assert_ne!(
        perspective.pixel(5, 0),
        none.pixel(5, 0),
        "the two texture paths must not agree, or one scale factor is untested"
    );
}

/// **A negative W flips the perspective texture coordinate's sign.**
///
/// Pinned RT64 divides each vertex's S/T by signed `w1`/`w2`/`w3`
/// (`src/gbi/rt64_gbi_rdp.cpp:512,523-525`). Negating the constant W in the
/// positive fixture therefore makes every S coordinate negative; the
/// four-texel clamped tile selects its FIRST texel rather than the distinct
/// positive-W texels.
///
/// This test formerly pinned the defect by requiring the negative-W result to
/// equal the positive magnitude. Keeping the same fixture and reversing that
/// expectation makes it a regression test for the signed divide.
#[test]
fn a_negative_w_flips_the_raw_s10_5_coordinate() {
    assert_eq!(
        crate::raw_dpc::triangle_span::texture_coordinates_s10_5(
            [65_536, 0, -262_144],
            true,
        ),
        (-8_192, 0),
        "[S, T, W] = [65536, 0, -262144] must preserve W's sign and yield raw S10.5 S = -8192"
    );
}

#[test]
fn a_negative_w_flips_coordinates_and_clamps_to_the_first_texel() {
    let (mut value, dx, de, dy) = perspective_texture_planes();
    value[2] = -PERSPECTIVE_W;
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .texture_perspective()
        .combine_texel_passthrough()
        .texture(0, 4, 1, TEXELS.to_vec())
        .triangle(
            Tri::flat()
                .left_major()
                .edges(2.0, 6.0)
                .rows(0..3)
                .texture_planes(value, dx, de, dy),
        )
        .run();

    for index in 0..TEXELS.len() {
        assert_eq!(
            frame.pixel(2 + index as u32, 0),
            TEXELS[0],
            "column {} under W = -2^20 must clamp its negative S coordinate to texel 0",
            2 + index
        );
    }
}

/// **`w <= 0` must not fault.**
///
/// Pinned RT64's signed floating divide accepts negative W and lets zero W
/// produce IEEE infinity or NaN (`src/gbi/rt64_gbi_rdp.cpp:512,523-525`). A
/// near-plane crossing must therefore keep rasterizing rather than panic,
/// refuse, or abort the packet.
///
/// This test pins completion across zero and extreme denominators. The exact
/// negative-W texel selection is pinned separately above and by the parity
/// corpus, where it has a hand-derived answer.
#[test]
fn a_non_positive_w_samples_garbage_without_faulting() {
    for w in [0i32, -1, -PERSPECTIVE_W, i32::MIN] {
        let (mut value, dx, de, dy) = perspective_texture_planes();
        value[2] = w;
        let frame = Rdp::new(16, 8)
            .cycle(CycleType::One)
            .texture_perspective()
            .combine_texel_passthrough()
            .texture(0, 4, 1, TEXELS.to_vec())
            .triangle(
                Tri::flat()
                    .left_major()
                    .edges(2.0, 6.0)
                    .rows(0..3)
                    .texture_planes(value, dx, de, dy),
            )
            .try_run()
            .unwrap_or_else(|refusal| {
                panic!("W = {w} must rasterize as defined garbage, not refuse: {refusal:?}")
            });

        assert_eq!(
            frame.write_ranges(),
            vec![(0x2004, 8), (0x2024, 8), (0x2044, 8)],
            "W = {w} must still declare and fill its three covered scanlines"
        );
    }
}

/// A second four-texel palette, disjoint from [`TEXELS`] in every entry, so a
/// pixel that read the wrong LOAD is as visible as one that read the wrong
/// texel within a load.
const SECOND_TEXELS: [u16; 4] = [0x8421, 0x1085 ^ 0xFFFE, 0x7BDF, 0x0421];

/// **The TMEM prefix rule, at the seam the brief names as the hard part.**
///
/// Two triangles in ONE packet with a `LoadBlock` BETWEEN them. The first
/// must sample the first load's texels; the second must sample the second's.
///
/// This is the distinction a per-packet TMEM image cannot make. Captured
/// triangle packets carry NINE loads each, and the identical defect has
/// already shipped once in this crate on the GPU side -- a single projection
/// sealed per `draw_admitted_triangles` call meant the sixth measured
/// packet drew the seventh sprite seven times. A test that staged both loads
/// BEFORE both triangles would pass with either implementation, because both
/// draws would legitimately observe the last load.
///
/// It also pins the direction: swapping the two assertions fails, so this
/// cannot pass by the two draws merely DIFFERING.
#[test]
fn two_triangles_straddling_a_load_sample_the_texture_each_one_saw() {
    let (value, dx, de, dy) = non_perspective_texture_planes();
    let textured = |rows: std::ops::Range<i16>| {
        Tri::flat()
            .left_major()
            .edges(2.0, 6.0)
            .rows(rows)
            .texture_planes(value, dx, de, dy)
    };
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .dither_disabled()
        .combine_texel_passthrough()
        // Load #1, then the triangle on rows 0..2, then load #2 into the SAME
        // tile, then the triangle on rows 4..6. Same tile deliberately: a
        // fixture using two different tiles would pass even if the prefix
        // were ignored, because the tile descriptors alone would separate
        // them.
        .texture(0, 4, 1, TEXELS.to_vec())
        .triangle(textured(0..2))
        .texture(0, 4, 1, SECOND_TEXELS.to_vec())
        .triangle(textured(4..6))
        .run();

    for (index, expected) in TEXELS.iter().enumerate() {
        assert_eq!(
            frame.pixel(2 + index as u32, 0),
            *expected,
            "the FIRST triangle precedes the second load and must sample the first"
        );
    }
    for (index, expected) in SECOND_TEXELS.iter().enumerate() {
        assert_eq!(
            frame.pixel(2 + index as u32, 4),
            *expected,
            "the SECOND triangle follows the second load and must sample it"
        );
    }
    // The two palettes are disjoint, so "each saw its own" is a real claim
    // rather than one satisfiable by both draws reading the same thing.
    assert_ne!(
        frame.pixel(2, 0),
        frame.pixel(2, 4),
        "the two loads must be distinguishable at the pixel this test reads"
    );
}

/// **A raw triangle's tile comes from its OWN wire field, not a frozen 0.**
///
/// `RawTriangle::tile()` is wire word 0 bits 18:16 -- a real field, read by
/// the CPU executor this harness drives. `PlanCollector`'s
/// `bound_tile_index` once froze it to 0 for the GPU uniform path, with a
/// comment claiming "it carries no tile field of its own to read"; that
/// claim was wrong and the GPU arm now reads the same field (see
/// `production.rs`'s own
/// `plan_collector_binds_the_tile_a_raw_triangle_s_own_wire_word_names`).
///
/// The fixture puts DIFFERENT texels in tile 0 and tile 5 and points the
/// triangle at tile 5, so an implementation reading tile 0 samples the wrong
/// sprite -- the defect class this crate has already shipped once. Every other
/// texture test here uses tile 0, where the correct and incorrect answers
/// coincide, so this mutant survived until this test existed.
///
/// The two tiles are loaded at DISJOINT TMEM addresses, so the second load
/// cannot overwrite the first and "wrong tile" is distinguishable from
/// "clobbered TMEM".
#[test]
fn a_textured_triangle_samples_the_tile_its_own_wire_word_names() {
    let (value, dx, de, dy) = non_perspective_texture_planes();
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .dither_disabled()
        .combine_texel_passthrough()
        .texture(0, 4, 1, TEXELS.to_vec())
        .texture_at(5, 4, 1, SECOND_TEXELS.to_vec(), 0x100)
        .triangle(
            Tri::flat()
                .left_major()
                .tile(5)
                .edges(2.0, 6.0)
                .rows(0..3)
                .texture_planes(value, dx, de, dy),
        )
        .run();

    for (index, expected) in SECOND_TEXELS.iter().enumerate() {
        assert_eq!(
            frame.pixel(2 + index as u32, 0),
            *expected,
            "the triangle names tile 5, so column {} must read tile 5's texel, \
             not tile 0's {:#06x}",
            2 + index,
            TEXELS[index]
        );
    }
    assert_ne!(
        SECOND_TEXELS[0], TEXELS[0],
        "the two tiles must differ at the column this test reads"
    );
}

/// **A tile with an ODD T origin still reads back exactly what its load
/// wrote.**
///
/// TMEM's odd rows carry a 4-byte bank exchange, and the reader must land on
/// the same bank the writer used. What decides that bank is the
/// TILE-RELATIVE row and nothing else. Pinned RT64 derives `oddRow` from
/// `texelInt.y & 1` with no T-origin term, then exchanges adjacent four-byte
/// words while preserving the byte offset
/// (`src/shaders/TextureDecoder.hlsli:17-25,149-150`, commit `f0728a2`). See
/// `tmem/read.rs::odd_row_exchange`.
///
/// The T ORIGIN is therefore not part of the rule, and this test's job is to
/// prove that an odd origin does not perturb the round trip. It is the
/// regression guard for the defect fixed in this lane: the LoadBlock writer
/// used to add a `source_t` term the reader answered with a `low_t` term, so
/// the two disagreed and every texel on a disagreeing row came back from the
/// wrong 4-byte half.
///
/// **What this harness can and cannot stage.** The harness loads every
/// texture with a `line = 1` LoadBlock at `DXT = 0`, and a LoadBlock word
/// lands on TMEM row `(word * dxt) >> 11`, so every word here is written on
/// tile-relative row 0 and none of them takes the write-side exchange. That
/// is a real, physical load shape -- DXT 0 genuinely means "no row advance"
/// -- but it means this fixture cannot exhibit an exchanged row, and a
/// version of it that sampled tile row 1 was asserting something the RDP
/// would not produce either: hardware would read row 1 through the exchange
/// and find bytes the DXT-0 load had written unexchanged.
///
/// So the tile origin here is EVEN and both sampled texels sit on
/// tile-relative row 0. What the test still pins -- and the reason it is
/// worth keeping -- is that a nonzero T origin does not perturb the round
/// trip at all, which is exactly what breaks if an origin term is
/// reintroduced on either side of the exchange. The word-level fixture for a
/// genuinely exchanged row is
/// `production::execute::lane_mapping_tests::linear_odd_row_full_word_exchanges_lane_halves`,
/// which exercises the odd-row XOR-4 lane exchange directly.
///
/// Every other texture fixture in this file uses `low_t = 0`, where a
/// nonzero origin and a zero one coincide, so this is the only place an
/// origin term would show up at the guest-bytes seam.
#[test]
fn a_tile_with_an_odd_t_origin_reads_the_xor4_bank_its_load_wrote() {
    // `low_t = 2` puts the tile's two rows at T = 2 and T = 3, so sampling
    // T = 2 reads the tile's FIRST row -- tile-relative row 0, which is where
    // the DXT-0 load actually wrote every word. The origin is nonzero, so a
    // reader that folded `low_t` into the exchange would flip the bank and
    // return a texel four bytes away; the origin is EVEN, so it also does not
    // accidentally cancel against a writer-side `source_t` term.
    const LOW_T: u32 = 2;
    let t_texel = LOW_T;
    let (mut value, dx, de, dy) = non_perspective_texture_planes();
    value[1] = PLANE_HALF_TEXEL + (t_texel as i32) * PLANE_PER_TEXEL;

    let rows: Vec<u16> = TEXELS
        .iter()
        .copied()
        .chain(SECOND_TEXELS.iter().copied())
        .collect();
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .combine_texel_passthrough()
        .texture(0, 4, 2, rows)
        .with_low_t(LOW_T)
        .triangle(
            Tri::flat()
                .left_major()
                .edges(2.0, 6.0)
                .rows(0..3)
                .texture_planes(value, dx, de, dy),
        )
        .run();

    // The first row of the staged image is TEXELS, written unexchanged, so it
    // must read back unexchanged -- asserted per column so a single
    // coincidental match cannot carry the test.
    for (index, expected) in TEXELS.iter().enumerate() {
        assert_eq!(
            frame.pixel(2 + index as u32, 0),
            *expected,
            "column {} must read the tile's first row exactly as its load wrote \
             it; a nonzero T origin is not part of the XOR4 bank rule",
            2 + index
        );
    }
    // The exchange this test guards against would return a texel four bytes
    // away, which within this row is the texel two columns over. Asserting
    // the two rows differ keeps that a real discrimination rather than a
    // coincidence.
    assert_ne!(
        TEXELS[0], SECOND_TEXELS[0],
        "the two staged rows must differ for a wrong-bank read to be visible"
    );
}

/// **An S10.5 coordinate that overflows `i16` SATURATES; it does not wrap.**
///
/// The `w <= 0` rule guarantees the perspective divide never faults, which
/// means it can and does produce coordinates far outside S10.5's range -- so
/// the narrowing to `i16` must have a defined, correct answer for one. The
/// difference is directly visible: a saturated coordinate clamps to the
/// tile's LAST texel, while a wrapped one (`as i32 as i16`) folds back to the
/// FIRST. On a real frame that is the difference between a stretched edge and
/// a tear.
///
/// The fixture drives it there with constant positive Q16.16 S=16 and
/// W=1/64, both large enough to survive the RDP span latch's low-bit masks.
/// `(S / W) * 32768 = 33,554,432` in S10.5 -- three orders of magnitude
/// past `i16::MAX`. Saturating gives 32767, which
/// the tile's clamp addressing (mask 0) folds to texel 3; wrapping gives
/// `33554432 & 0xffff = 0`, i.e. texel 0.
///
/// Every fixture above keeps its coordinates comfortably in range, which is
/// why a wrapping mutant survived all of them.
#[test]
fn an_overflowing_texture_coordinate_saturates_to_the_last_texel_not_the_first() {
    let (mut value, dx, de, dy) = perspective_texture_planes();
    // Isolate tcdiv narrowing from the span interpolator: a constant positive
    // S reaches every covered pixel without wrapping the RDP's signed
    // attribute accumulator first, while S/W still overflows S10.5 by 2x.
    value[0] = 1 << 20;
    value[2] = 1 << 10;
    let mut dx = dx;
    dx[0] = 0;
    let frame = Rdp::new(16, 8)
        .cycle(CycleType::One)
        .texture_perspective()
        .combine_texel_passthrough()
        .texture(0, 4, 1, TEXELS.to_vec())
        .triangle(
            Tri::flat()
                .left_major()
                .edges(2.0, 6.0)
                .rows(0..3)
                .texture_planes(value, dx, de, dy),
        )
        .run();

    for column in 2..6 {
        assert_eq!(
            frame.pixel(column, 0),
            TEXELS[3],
            "column {column}'s coordinate overflows S10.5 and must clamp to the tile's \
             LAST texel {:#06x}, not wrap to its first {:#06x}",
            TEXELS[3],
            TEXELS[0]
        );
    }
}

/// **A triangle taller than its colour target must not declare rows past the
/// target's end.**
///
/// `plan_raw_triangle` bounds its row walk by INSTALLED RDRAM and a 4096-row
/// cap, because `SetColorImage` carries no height and the target extent does
/// not exist at decode time. On a 4MB RDRAM that bound is far looser than the
/// real target, so a triangle whose YL reaches past the target's last row
/// declares byte ranges beyond the target -- and `verify_accesses_inside`
/// refuses the whole PACKET by name before the executor's own row-count guard
/// can be consulted.
///
/// A captured run aborted at 280 VI swaps with
/// "FillRectangle access #59 names a range outside its own color target's
/// full extent". The defect is NOT specific to textured triangles -- it was
/// simply unreachable while the decoder refused every triangle in the stream.
#[test]
fn a_triangle_taller_than_its_target_does_not_declare_rows_past_the_targets_end() {
    // A target 4 rows tall, and a triangle spanning 8 -- so rows 4..8 exist
    // in the decoder's walk and not in the target.
    let frame = Rdp::new(16, 4)
        .cycle(CycleType::One)
        .combine_prim_passthrough()
        .prim_color(PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..8))
        .run();

    for (start, _len) in frame.write_ranges() {
        let offset = start - TARGET_ADDRESS;
        assert!(
            offset < 16 * 4 * 2,
            "declared write at {start:#x} (offset {offset}) lies past the \
             16x4 RGBA16 target's own 128 bytes"
        );
    }
    // The rows that DO exist are still drawn, so this is not satisfied by
    // declaring nothing at all.
    for y in 0..4 {
        for x in 2..6 {
            frame.assert_pixel(x, y, PRIM_RGBA16);
        }
    }
}

/// Cross-backend differential boundary matrix: drives identical raw-DPC wire
/// packets through BOTH `fn64_render_reference::ReferenceBackend` and
/// `WgpuBackend` and asserts 100% byte-for-byte RDRAM parity across:
/// - reversed/empty `TextureRectangle` (0-pixel hardware no-op),
/// - texrects clipped by the target width, height, or scissor (OneCycle `0x24`,
///   `TextureRectangleFlip` `0x25`, and `Copy`-cycle `0x24`),
/// - reversed `FillRectangle` (`x0 > x1` / `y0 > y1`),
/// - fractional 10.2 `FillRectangle` edges,
/// - fully scissored-away and partially scissored `FillRectangle`,
/// - multi-`SetColorImage` packets (Z-buffer clear + color-buffer clear + draw).
#[test]
fn cross_backend_differential_primitive_boundary_matrix() {
    use fn64_render::RenderConfig;

    const W: u32 = 16;
    const H: u32 = 8;
    const ZBUF_ADDR: u32 = 0x1800;
    const CBUF_ADDR: u32 = TARGET_ADDRESS; // 0x2000
    const TARGET_BYTES: usize = (W * H * 2) as usize;

    fn set_color_image_words(addr: u32, width: u32) -> [u32; 2] {
        [
            (0x3fu32 << 24) | (0 << 21) | (2 << 19) | (width - 1),
            addr,
        ]
    }
    fn set_fill_color_words(color: u32) -> [u32; 2] {
        [0x37u32 << 24, color]
    }
    fn fill_rect_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x36u32 << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
        ]
    }
    fn set_scissor_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x2du32 << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
        ]
    }
    fn reversed_texrect_words() -> [u32; 4] {
        // ulx=40 (10px), lrx=4 (1px) -> empty/reversed
        [
            (0x24u32 << 24) | (4 << 12) | 4,
            (40 << 12) | 40,
            0,
            0x1000_0400,
        ]
    }

    let run_target = |target_bytes: usize,
                      name: &str,
                      words: &[u32],
                      texture_bytes: &[u8],
                      watch_addrs: &[u32],
                      texrect_ranges: Option<&[(u32, u32)]>| {
        // 1. Run on ReferenceBackend (native RDRAM word-swapped storage).
        let mut ref_rdram = vec![0xA5u8; LAYOUT_BYTES as usize];
        for (i, &w) in words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        for (i, &b) in texture_bytes.iter().enumerate() {
            ref_rdram[(TEXTURE_ADDRESS as usize + i) ^ 3] = b;
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF_ADDR, true)
            .unwrap_or_else(|e| panic!("[{name}] reference failed: {e}"));

        // Extract logical big-endian target bytes from ReferenceBackend's XOR-3 RDRAM.
        let ref_logical = |addr: u32| -> Vec<u8> {
            (0..TARGET_BYTES)
                .map(|i| ref_rdram[(addr as usize + i) ^ 3])
                .collect()
        };

        // 2. Run on WgpuBackend through the full plan -> execute -> publish seam.
        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0xA5u8; LAYOUT_BYTES as usize];
        for (i, &b) in texture_bytes.iter().enumerate() {
            wgpu_rdram[TEXTURE_ADDRESS as usize + i] = b;
        }
        let request = session.plan_request(capture(words.to_vec()));
        let planned = wgpu_backend
            .plan_raw_dpc(request)
            .unwrap_or_else(|e| panic!("[{name}] wgpu plan failed: {e}"));
        let declared_color_bytes = planned.declared_color_write_bytes();
        let read_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let start = read.range().start().get() as usize;
                    let len = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[start..start + len].to_vec())
                        .unwrap()
                })
                .collect(),
        );
        let bound = session
            .finalize_and_submit(planned, read_capture)
            .unwrap();
        let submission = bound.submission();
        let prepared = wgpu_backend
            .execute_raw_dpc(bound)
            .unwrap_or_else(|e| panic!("[{name}] wgpu execute failed: {e}"));
        let staged = wgpu_backend.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("[{name}] expected RDRAM staged write");
                };
                range
            })
            .collect();
        if let Some(texrect_ranges) = texrect_ranges {
            assert_eq!(
                declared_color_bytes,
                TARGET_BYTES as u64
                    + texrect_ranges
                        .iter()
                        .map(|&(_, len)| u64::from(len))
                        .sum::<u64>(),
                "[{name}] the plan must declare the clear and only the surviving texrect pixels"
            );
            assert_eq!(
                staged_ranges
                    .iter()
                    .skip(1)
                    .map(|range| (range.start().get(), range.len()))
                    .collect::<Vec<_>>(),
                texrect_ranges,
                "[{name}] texrect write ranges after the full-target clear"
            );
            let unchanged = ref_logical(CBUF_ADDR)
                .chunks_exact(2)
                .filter(|pixel| *pixel == CLEAR_COLOR_RGBA16.to_be_bytes())
                .count();
            let drawn_bytes: u32 = texrect_ranges.iter().map(|&(_, len)| len).sum();
            assert_eq!(
                unchanged,
                (TARGET_BYTES - drawn_bytes as usize) / 2,
                "[{name}] reference must change exactly the pixels covered by the clipped draw"
            );
        }
        let committed = session
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let copyback_payloads = wgpu_backend.committed_guest_render_target_bytes(submission);
        assert_eq!(
            copyback_payloads.len(),
            staged_ranges.len(),
            "[{name}] copyback payload count must match staged write count"
        );
        for (range, bytes) in staged_ranges.iter().zip(copyback_payloads.iter()) {
            let start = range.start().get() as usize;
            let len = range.len() as usize;
            wgpu_rdram[start..start + len].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = session.seal_publication(committed, ready).unwrap();
        let _ = wgpu_backend.publish_raw_dpc(capsule);

        // 3. Assert 100% byte-for-byte parity on every watched target buffer (both resident and guest RDRAM copyback)!
        let registry = wgpu_backend
            .color_targets()
            .expect("published packet must populate color target registry");
        for &addr in watch_addrs {
            let wgpu_bytes = registry
                .residents()
                .iter()
                .find(|r| r.key().address().get() == addr)
                .unwrap_or_else(|| panic!("[{name}] wgpu did not publish resident at {addr:#x}"))
                .device_bytes()
                .device_bytes();
            let expected = ref_logical(addr);
            assert_eq!(
                wgpu_bytes,
                &expected[..target_bytes],
                "[{name}] WgpuBackend resident diverged from ReferenceBackend at target {addr:#x}"
            );
            let start = addr as usize;
            assert_eq!(
                &wgpu_rdram[start..start + expected.len()],
                &expected[..],
                "[{name}] WgpuBackend guest RDRAM copyback diverged from ReferenceBackend at target {addr:#x}"
            );
        }
        ref_logical(CBUF_ADDR)
    };

    // Programming Manual ch. 15, Fig. 15.5.4. Clipping preserves the
    // absolute fill-byte phase. The next draw writes red as intensity.
    {
        let mut words = Vec::new();
        words.extend(set_scissor_words(4, 0, 40, 32));
        words.extend(set_other_mode(3, 0));
        words.extend([(0x3f << 24) | (4 << 21) | (1 << 19) | (W - 1), CBUF_ADDR]);
        words.extend(set_fill_color_words(0x1234_5678));
        words.extend(fill_rect_words(0, 0, 60, 28));
        words.extend([0x2f00_00f0, 0x0f0a_4000]);
        words.extend([0x3a00_0000, 0xf050_20ff]);
        words.extend([0x3cff_ffff, 0xfffd_f6db]);
        words.extend([0x0880_0010, 0x0010_0004, 2 << 16, 0, 2 << 16, 0, 6 << 16, 0]);
        let bytes = run_target(
            (W * H) as usize,
            "intensity-fill-triangle",
            &words,
            &[],
            &[CBUF_ADDR],
            None,
        );
        assert_eq!(
            &bytes[..11],
            &[0xa5, 0x34, 0x56, 0x78, 0x12, 0x34, 0x56, 0x78, 0x12, 0x34, 0xa5]
        );
        assert_eq!(&bytes[18..22], &[0xf0; 4]);
        assert!(bytes[(W * H) as usize..].iter().all(|&b| b == 0xa5));
    }

    let run_both = |name: &str,
                    words: &[u32],
                    texture: &[u8],
                    addrs: &[u32],
                    ranges: Option<&[(u32, u32)]>| {
        run_target(TARGET_BYTES, name, words, texture, addrs, ranges);
    };

    // Case 1: Multi-SetColorImage (Z-buffer clear + color-buffer clear)
    {
        let mut words = Vec::new();
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend(set_other_mode(3, 0)); // Fill cycle
        words.extend(set_color_image_words(ZBUF_ADDR, W));
        words.extend(set_fill_color_words(0xFFFC_FFFC));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x1085_1085));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        run_both(
            "multi-set-color-image-zbuf-then-cbuf",
            &words,
            &[],
            &[ZBUF_ADDR, CBUF_ADDR],
            None,
        );
    }

    // Case 2: Reversed/empty TextureRectangle + reversed FillRectangle + fractional + scissored FillRectangle
    {
        let tex = StagedTexture {
            tile: 0,
            width: 4,
            height: 1,
            texels: vec![0xF801, 0x07C1, 0x003F, 0xFFFF],
            after_triangles: 0,
            low_t: 0,
            tmem_word_address: 0,
        };
        let mut words = Vec::new();
        words.extend(tex.words());
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend(set_other_mode(3, 0)); // Fill cycle
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x1085_1085));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        // Reversed fill (x0=10 > x1=2) -> valid 0-pixel draw
        words.extend(set_fill_color_words(0xF801_F801));
        words.extend(fill_rect_words(40, 0, 8, 12));
        // Fractional 10.2 fill -> truncates to (1,1)..=(4,3)
        words.extend(fill_rect_words(5, 6, 17, 15));
        // Scissored-away fill -> valid 0-pixel draw (4-pixel-aligned scissor 0..4)
        words.extend(set_scissor_words(0, 0, 16, 16));
        words.extend(fill_rect_words(32, 16, 48, 24));
        // Reversed/empty texrect -> valid 0-pixel draw
        words.extend(set_other_mode(2, 0)); // Copy cycle
        words.extend(reversed_texrect_words());
        run_both(
            "degenerate-reversed-fractional-scissored-primitives",
            &words,
            &tex.source_bytes(),
            &[CBUF_ADDR],
            None,
        );
    }

    // Case 3: SetTile + LoadTile (no explicit SetTileSize) -> TextureRectangle sampling that tile.
    // Hardware LoadTile/LoadBlock/LoadTlut write the tile's uls/ult/lrs/lrt registers directly.
    {
        let texels: [u16; 4] = [0xF801, 0x07C1, 0x003F, 0xFFFF];
        let mut tex_bytes = Vec::with_capacity(8);
        for t in texels {
            tex_bytes.extend_from_slice(&t.to_be_bytes());
        }
        let mut words = Vec::new();
        // SetTextureImage: RGBA16 (fmt=0, siz=2), width=4 (wire width-1 = 3), addr=TEXTURE_ADDRESS
        words.extend([(0x3D << 24) | (0 << 21) | (2 << 19) | 3, TEXTURE_ADDRESS]);
        // SetTile: tile=2, RGBA16, line=1 (8 bytes/row), tmem=0
        words.extend([(0x35 << 24) | (0 << 21) | (2 << 19) | (1 << 9), 2 << 24]);
        // LoadSync
        words.extend([0x26 << 24, 0]);
        // LoadTile: tile=2, uls=0, ult=0, lrs=3*4=12, lrt=0 (NO SetTileSize!)
        words.extend([0x34 << 24, (2 << 24) | (12 << 12)]);
        // Clear color buffer
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend(set_other_mode(3, 0)); // Fill cycle
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x1085_1085));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        // Copy-cycle TextureRectangle at (2, 1)..=(5, 1) sampling tile=2
        words.extend([0x3C << 24, 0]); // SetCombine
        words.extend(set_other_mode(2, 0)); // Copy cycle
        let ulx = 2u32 * 4;
        let uly = 1u32 * 4;
        let lrx = 5u32 * 4;
        let lry = 1u32 * 4;
        words.extend([
            (0x24 << 24) | (lrx << 12) | lry,
            (2 << 24) | (ulx << 12) | uly,
            0,                   // s=0, t=0
            (4096u32 << 16) | 1024, // dsdx=4.0 (Copy cycle 4 texels/clock -> 1 texel/pixel), dtdy=1.0
        ]);
        run_both(
            "load-tile-sets-tile-size-without-set-tile-size",
            &words,
            &tex_bytes,
            &[CBUF_ADDR],
            None,
        );
    }

    // Case 4: Textured raw-triangle opcode (0x0A) with NO bound tile + non-textured
    // OneCycle PRIMITIVE combiner + Bayer alpha dither (AlphaDither::Pattern with
    // RgbDither::Disabled -> hardware Bayer matrix).
    {
        let mut words = Vec::new();
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend(set_other_mode(3, 0)); // Fill cycle
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x1085_1085));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        // OneCycle (cycle=0), RgbDither::Disabled (bits 7:6 = 3), AlphaDither::Pattern (bits 5:4 = 0) -> Bayer!
        // Low word: G_RM_OPA_SURF (0x0F0A_4000 — CLR_IN * 0 + CLR_IN * 1, no framebuffer read).
        words.extend([
            (0x2F << 24) | (3 << 6), // OtherMode high: OneCycle + RgbDither::Disabled + AlphaDither::Pattern
            0x0F0A_4000,             // OtherMode low: G_RM_OPA_SURF
        ]);
        // SetPrimColor: RGBA(240, 80, 32, 132) — alpha low 3 bits = 4 exercises Bayer thresholds 0..7!
        words.extend([0x3A << 24, (240u32 << 24) | (80u32 << 16) | (32u32 << 8) | 132u32]);
        // SetCombine: G_CC_PRIMITIVE in BOTH cycle 0 and cycle 1 (standard N64 OneCycle encoding):
        // (0 - 0) * 0 + PRIMITIVE (color & alpha), no TEX0/TEX1 reads!
        words.extend([(0x3C << 24) | 0x00FF_FFFF, 0xFFFD_F6DB]);
        // Textured triangle opcode 0x0A (left-major, tile=0, NEVER bound!), rows 1..4, x in [2, 6):
        // Edge coefficients (8 words) + Texture coefficients (16 words = 0).
        let yh: u32 = 1 << 2;
        let ym: u32 = 4 << 2;
        let yl: u32 = 4 << 2;
        let xl: u32 = 2 << 16;
        let xh: u32 = 2 << 16;
        let xm: u32 = 6 << 16;
        words.extend([
            (0x0A << 24) | (1 << 23) | yl, // left-major, tile=0, yl
            (ym << 16) | yh,               // ym, yh
            xl,
            0, // dxl/dy = 0
            xh,
            0, // dxh/dy = 0
            xm,
            0, // dxm/dy = 0
        ]);
        words.extend([0u32; 16]); // texture S/T/W block (ignored by non-textured combiner)
        run_both(
            "textured-tri-nontextured-combiner-and-bayer-alpha-dither",
            &words,
            &[],
            &[CBUF_ADDR],
            None,
        );
    }

    let mut setup = Rdp::new(W, H)
        // Same point-sampled TEXEL0 passthrough as the conformance fixture.
        .combine((0x88_7f10, 0x88fc_f279))
        .texture(0, 4, 1, vec![0xF801, 0x07C1, 0x003F, 0xFFFF]);
    // G_TC_FILT passes RGBA through, with point sampling and dithering disabled.
    setup.other_mode_high = (6 << 9) | 0xf0;
    let texture = setup.textures[0].source_bytes();
    let mut words = setup.clear_words();
    let mut draw = setup.draw_words();
    // Use the one-row LoadTile from the copy-mode case above.
    draw.truncate(draw.len() - 2);
    draw.extend([word(0x34, 0), 12 << 12]);
    words.extend(draw);
    for (name, bounds, scissor, ranges) in [
        (
            "texrect over target height",
            [0, 0, 16, 11],
            None,
            vec![(CBUF_ADDR, 256)],
        ),
        // The ceil of each .75 scissor edge gives x in 3..7 and y in 2..5.
        (
            "texrect cut by fractional scissor",
            [1, 0, 9, 7],
            Some([11, 7, 27, 19]),
            vec![
                (CBUF_ADDR + 70, 8),
                (CBUF_ADDR + 102, 8),
                (CBUF_ADDR + 134, 8),
            ],
        ),
        (
            "texrect over target width",
            [14, 1, 19, 3],
            None,
            vec![(CBUF_ADDR + 60, 4), (CBUF_ADDR + 92, 4)],
        ),
        ("texrect below target", [1, 8, 9, 11], None, vec![]),
        ("texrect right of target", [16, 1, 19, 3], None, vec![]),
        (
            "texrect outside scissor",
            [1, 4, 9, 7],
            Some([0, 0, 64, 16]),
            vec![],
        ),
    ] {
        let mut packet = words.clone();
        if let Some([left, top, right, bottom]) = scissor {
            packet.extend(set_scissor_words(left, top, right, bottom));
        }
        let [left, top, right, bottom] = bounds.map(|pixel| pixel * 4);
        packet.extend([
            word(0x24, (right << 12) | bottom),
            (left << 12) | top,
            0,
            1024 << 16,
        ]);
        run_both(name, &packet, &texture, &[CBUF_ADDR], Some(&ranges));
    }

    // TextureRectangleFlip (0x25) clipping over a 4x4 distinct-texel texture so
    // flipped S/T axis stepping and unslid clipped origin are verified byte for byte.
    let flip_texels = vec![
        0xF801, 0x07C1, 0x003F, 0xFFFF, // row 0
        0xFFC1, 0xF83F, 0x07FF, 0x8421, // row 1
        0xA001, 0x0501, 0x002B, 0xC631, // row 2
        0xD401, 0x06A1, 0x423F, 0xE71D, // row 3
    ];
    let mut flip_setup = Rdp::new(W, H)
        .combine((0x88_7f10, 0x88fc_f279))
        .texture(0, 4, 4, flip_texels);
    flip_setup.other_mode_high = (6 << 9) | 0xf0;
    let flip_texture = flip_setup.textures[0].source_bytes();
    let mut flip_words = flip_setup.clear_words();
    let mut flip_draw = flip_setup.draw_words();
    // Replace LoadBlock with a 4x4 LoadTile (lrs = 3*4 = 12, lrt = 3*4 = 12).
    flip_draw.truncate(flip_draw.len() - 2);
    flip_draw.extend([word(0x34, 0), (12 << 12) | 12]);
    flip_words.extend(flip_draw);
    for (name, bounds, scissor, ranges) in [
        // The ceil of each .75 scissor edge (7, 3, 23, 15) gives x in 2..6, y in 1..4.
        (
            "texrect flip cut by fractional scissor",
            [1, 0, 9, 7],
            Some([7, 3, 23, 15]),
            vec![
                (CBUF_ADDR + 36, 8),
                (CBUF_ADDR + 68, 8),
                (CBUF_ADDR + 100, 8),
            ],
        ),
        (
            "texrect flip over target width and height",
            [13, 5, 19, 10],
            None,
            vec![
                (CBUF_ADDR + 186, 6),
                (CBUF_ADDR + 218, 6),
                (CBUF_ADDR + 250, 6),
            ],
        ),
        (
            "texrect flip outside scissor",
            [1, 4, 9, 7],
            Some([0, 0, 64, 16]),
            vec![],
        ),
    ] {
        let mut packet = flip_words.clone();
        if let Some([left, top, right, bottom]) = scissor {
            packet.extend(set_scissor_words(left, top, right, bottom));
        }
        let [left, top, right, bottom] = bounds.map(|pixel| pixel * 4);
        packet.extend([
            word(0x25, (right << 12) | bottom),
            (left << 12) | top,
            0,
            (1024 << 16) | 1024,
        ]);
        run_both(name, &packet, &flip_texture, &[CBUF_ADDR], Some(&ranges));
    }

    // Copy-mode texrect clipping (inclusive wire lrx/lry; dsdx=4.0 -> 1 texel/pixel).
    // Set mask_s=2, mask_t=2 so the 4x4 tile wraps cleanly under Copy mode's clamp bypass.
    let mut copy_base = Vec::new();
    copy_base.extend([(0x3D << 24) | (2 << 19) | 3, TEXTURE_ADDRESS]);
    copy_base.extend([
        (0x35 << 24) | (2 << 19) | (1 << 9),
        (2 << 14) | (2 << 4),
    ]);
    copy_base.extend([0x26 << 24, 0]);
    copy_base.extend([0x34 << 24, (12 << 12) | 12]);
    copy_base.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
    copy_base.extend(set_other_mode(3, 0));
    copy_base.extend(set_color_image_words(CBUF_ADDR, W));
    copy_base.extend(set_fill_color_words(CLEAR_COLOR_WIRE));
    copy_base.extend(fill_rect_words(
        0,
        0,
        ((W - 1) * 4) as u16,
        ((H - 1) * 4) as u16,
    ));
    copy_base.extend([0x3C << 24, 0]);
    copy_base.extend(set_other_mode(2, 0));
    // Keep the absolute field parity even when the draw starts on an odd
    // line. The four texture rows are distinct so skipping must not slide T.
    for mode in [2, 3] {
        let mut scissor = set_scissor_words(1, 1, 13, 21);
        scissor[1] |= mode << 24;
        let ranges = if mode == 2 {
            [(CBUF_ADDR + 64, 6), (CBUF_ADDR + 128, 6)]
        } else {
            [(CBUF_ADDR + 32, 6), (CBUF_ADDR + 96, 6)]
        };
        let mut packet = copy_base.clone();
        // The reference validates Copy scissor alignment in four-pixel units.
        packet.extend([word(0x2d, 0), (mode << 24) | (16 << 12) | 32]);
        packet.extend([word(0x24, (60 << 12) | 16), 4, 0, (4096 << 16) | 1024]);
        let copy_ranges = ranges.map(|(start, _)| (start, 8));
        run_both("copy field", &packet, &flip_texture, &[CBUF_ADDR], Some(&copy_ranges));

        for cycle in [3, 0, 1] {
            let mut packet = copy_base.clone();
            packet.extend(scissor);
            packet.extend(set_other_mode(cycle, 0));
            packet.extend(set_fill_color_words(0xf801_f801));
            packet.extend([0x3a00_0000, 0xff00_00ff, 0x3cff_ffff, 0xfffd_f6db]);
            let mut fill = packet.clone();
            fill.extend(fill_rect_words(0, 4, 60, 20));
            run_both("fill field", &fill, &flip_texture, &[CBUF_ADDR], Some(&ranges));
            if cycle != 3 {
                let mut fractional = packet.clone();
                fractional.extend(fill_rect_words(1, 5, 11, 19));
                run_both("combined fractional fill", &fractional, &flip_texture, &[CBUF_ADDR], Some(&ranges));
                packet.extend([word(0x24, (64 << 12) | 20), 4, 0, 1024 << 16]);
                run_both("combined texrect field", &packet, &flip_texture, &[CBUF_ADDR], Some(&ranges));
            }
        }
    }

    for (name, bounds, scissor, ranges) in [
        (
            "copy texrect over target height",
            [0, 0, 15, 10],
            None,
            vec![(CBUF_ADDR, 256)],
        ),
        (
            "copy texrect over target width",
            [14, 1, 18, 2],
            None,
            vec![(CBUF_ADDR + 60, 4), (CBUF_ADDR + 92, 4)],
        ),
        // `fn64-render-reference/src/backend/validate.rs:258-271` requires all four
        // Copy-mode scissor edges to be multiples of 4 pixels (x in 4..8, y in 4..8).
        // Starting the rect at (1, 1) offsets both S and T origins by 3 mod 4 at the
        // clipped edge (4, 4), so sliding either origin to the scissor would fail parity.
        (
            "copy texrect cut by scissor",
            [1, 1, 10, 6],
            Some([16, 16, 32, 32]),
            vec![
                (CBUF_ADDR + 136, 8),
                (CBUF_ADDR + 168, 8),
                (CBUF_ADDR + 200, 8),
            ],
        ),
        (
            "copy texrect outside scissor",
            [1, 4, 8, 6],
            Some([0, 0, 64, 16]),
            vec![],
        ),
        ("copy texrect below target", [1, 8, 8, 10], None, vec![]),
    ] {
        let mut packet = copy_base.clone();
        if let Some([left, top, right, bottom]) = scissor {
            packet.extend(set_scissor_words(left, top, right, bottom));
        }
        let [left, top, right, bottom] = bounds.map(|pixel| pixel * 4);
        packet.extend([
            word(0x24, (right << 12) | bottom),
            (left << 12) | top,
            0,
            (4096u32 << 16) | 1024,
        ]);
        run_both(name, &packet, &flip_texture, &[CBUF_ADDR], Some(&ranges));
    }
}

/// Differential fixtures covering clipped-texrect packet shapes that do not
/// share a single clear+load packet:
/// 1. A load-free packet mixing clipped-away and visible texrects against
///    already-committed TMEM and color target state.
/// 2. A load-bearing packet containing only clipped-away texrects and no clear.
#[test]
fn cross_backend_differential_texrect_clipping_packet_mixes() {
    use fn64_render::RenderConfig;

    const W: u32 = 16;
    const H: u32 = 8;
    const CBUF_ADDR: u32 = TARGET_ADDRESS; // 0x2000
    const TARGET_BYTES: usize = (W * H * 2) as usize;

    fn set_scissor_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x2du32 << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
        ]
    }
    fn texrect_1x(bounds: [u32; 4]) -> [u32; 4] {
        let [left, top, right, bottom] = bounds.map(|pixel| pixel * 4);
        [
            word(0x24, (right << 12) | bottom),
            (left << 12) | top,
            0,
            1024 << 16,
        ]
    }
    fn run_ref_packet(
        ref_backend: &mut fn64_render_reference::ReferenceBackend,
        ref_rdram: &mut [u8],
        words: &[u32],
        name: &str,
    ) {
        for (i, &w) in words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        let end = COMMAND_START + (words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(ref_rdram, COMMAND_START, end, CBUF_ADDR, true)
            .unwrap_or_else(|e| panic!("[{name}] reference failed: {e}"));
    }
    fn run_wgpu_packet(
        wgpu_backend: &mut WgpuBackend,
        session: &mut fn64_render::RawDpcAbiSession,
        wgpu_rdram: &mut [u8],
        words: Vec<u32>,
        name: &str,
    ) -> (usize, u64, Vec<(u32, u32)>) {
        let request = session.plan_request(capture(words));
        let planned = wgpu_backend
            .plan_raw_dpc(request)
            .unwrap_or_else(|e| panic!("[{name}] wgpu plan failed: {e}"));
        let read_count = planned.guest_read_plan().reads().len();
        let declared_color_bytes = planned.declared_color_write_bytes();
        let read_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let start = read.range().start().get() as usize;
                    let len = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[start..start + len].to_vec())
                        .unwrap()
                })
                .collect(),
        );
        let bound = session
            .finalize_and_submit(planned, read_capture)
            .unwrap();
        let submission = bound.submission();
        let prepared = wgpu_backend
            .execute_raw_dpc(bound)
            .unwrap_or_else(|e| panic!("[{name}] wgpu execute failed: {e}"));
        let staged = wgpu_backend.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("[{name}] expected RDRAM staged write");
                };
                range
            })
            .collect();
        let committed = session
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let copyback_payloads = wgpu_backend.committed_guest_render_target_bytes(submission);
        assert_eq!(copyback_payloads.len(), staged_ranges.len());
        for (range, bytes) in staged_ranges.iter().zip(copyback_payloads.iter()) {
            let start = range.start().get() as usize;
            let len = range.len() as usize;
            wgpu_rdram[start..start + len].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = session.seal_publication(committed, ready).unwrap();
        let outcome = wgpu_backend.publish_raw_dpc(capsule);
        assert_eq!(
            outcome.submission(),
            submission,
            "[{name}] published outcome must match the submitted packet"
        );
        let range_pairs = staged_ranges
            .iter()
            .map(|range| (range.start().get(), range.len()))
            .collect();
        (read_count, declared_color_bytes, range_pairs)
    }

    let mut setup = Rdp::new(W, H)
        .combine((0x88_7f10, 0x88fc_f279))
        .texture(0, 4, 1, vec![0xF801, 0x07C1, 0x003F, 0xFFFF]);
    setup.other_mode_high = (6 << 9) | 0xf0;
    let texture = setup.textures[0].source_bytes();
    let mut load_draw_words = setup.draw_words();
    load_draw_words.truncate(load_draw_words.len() - 2);
    load_draw_words.extend([word(0x34, 0), 12 << 12]);

    // Case A: load-free packet mixing visible and clipped-away texrects.
    {
        let mut ref_rdram = vec![0xA5u8; LAYOUT_BYTES as usize];
        let mut wgpu_rdram = vec![0xA5u8; LAYOUT_BYTES as usize];
        for (i, &b) in texture.iter().enumerate() {
            ref_rdram[(TEXTURE_ADDRESS as usize + i) ^ 3] = b;
            wgpu_rdram[TEXTURE_ADDRESS as usize + i] = b;
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);

        // Packet 1: commit TMEM and clear the color buffer.
        let mut packet1 = setup.clear_words();
        packet1.extend(load_draw_words.clone());
        run_ref_packet(&mut ref_backend, &mut ref_rdram, &packet1, "load-free-setup");
        let (reads1, color_bytes1, ranges1) = run_wgpu_packet(
            &mut wgpu_backend,
            &mut session,
            &mut wgpu_rdram,
            packet1,
            "load-free-setup",
        );
        assert!(reads1 > 0, "setup packet loads TMEM");
        assert_eq!(color_bytes1, TARGET_BYTES as u64);
        assert_eq!(ranges1, vec![(CBUF_ADDR, TARGET_BYTES as u32)]);

        // Packet 2: strictly load-free, no clear, mixing clipped-away and visible texrects.
        let mut load_free_setup = Rdp::new(W, H).combine((0x88_7f10, 0x88fc_f279));
        load_free_setup.other_mode_high = (6 << 9) | 0xf0;
        let mut packet2 = load_free_setup.draw_words();
        packet2.extend(set_scissor_words(11, 7, 27, 19)); // surviving x in 3..7, y in 2..5
        packet2.extend(texrect_1x([0, 0, 2, 2])); // clipped away left/above scissor
        packet2.extend(texrect_1x([1, 0, 9, 7])); // visible, clipped to x in 3..7, y in 2..5
        packet2.extend(texrect_1x([16, 1, 19, 3])); // clipped away right of target

        run_ref_packet(&mut ref_backend, &mut ref_rdram, &packet2, "load-free-mixed");
        let (reads2, color_bytes2, ranges2) = run_wgpu_packet(
            &mut wgpu_backend,
            &mut session,
            &mut wgpu_rdram,
            packet2,
            "load-free-mixed",
        );
        let expected_ranges = vec![
            (CBUF_ADDR + 70, 8),
            (CBUF_ADDR + 102, 8),
            (CBUF_ADDR + 134, 8),
        ];
        assert_eq!(reads2, 0, "load-free packet must declare zero guest reads");
        assert_eq!(color_bytes2, 24);
        assert_eq!(ranges2, expected_ranges);

        let ref_logical: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();
        let unchanged = ref_logical
            .chunks_exact(2)
            .filter(|pixel| *pixel == CLEAR_COLOR_RGBA16.to_be_bytes())
            .count();
        assert_eq!(
            unchanged,
            (TARGET_BYTES - 24) / 2,
            "only the visible texrect's 12 surviving pixels may differ from clear"
        );
        let wgpu_resident = wgpu_backend
            .color_targets()
            .expect("resident published")
            .residents()
            .iter()
            .find(|r| r.key().address().get() == CBUF_ADDR)
            .expect("color buffer resident present")
            .device_bytes()
            .device_bytes();
        assert_eq!(wgpu_resident, &ref_logical[..]);
        assert_eq!(
            &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES],
            &ref_logical[..]
        );
    }

    // Case B: load-bearing packet containing only clipped-away texrects with no clear,
    // followed by a load-free visible draw proving the clipped packet's TMEM load committed.
    {
        let mut ref_rdram = vec![0xA5u8; LAYOUT_BYTES as usize];
        let mut wgpu_rdram = vec![0xA5u8; LAYOUT_BYTES as usize];
        for (i, &b) in texture.iter().enumerate() {
            ref_rdram[(TEXTURE_ADDRESS as usize + i) ^ 3] = b;
            wgpu_rdram[TEXTURE_ADDRESS as usize + i] = b;
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);
        let tmem_before = wgpu_backend.physical_tmem().identity();

        let mut packet = load_draw_words.clone();
        packet.extend(set_scissor_words(0, 0, 64, 16)); // rows 0..4
        packet.extend(texrect_1x([1, 4, 9, 7])); // below scissor
        packet.extend(texrect_1x([16, 0, 19, 3])); // right of target
        packet.extend(texrect_1x([0, 8, 8, 10])); // below target

        run_ref_packet(
            &mut ref_backend,
            &mut ref_rdram,
            &packet,
            "load-bearing-clipped-only",
        );
        let (reads, color_bytes, ranges) = run_wgpu_packet(
            &mut wgpu_backend,
            &mut session,
            &mut wgpu_rdram,
            packet,
            "load-bearing-clipped-only",
        );
        assert!(reads > 0, "load-bearing packet must declare TMEM guest reads");
        assert_eq!(color_bytes, 0, "clipped-only packet must declare zero color writes");
        assert!(ranges.is_empty(), "clipped-only packet must stage zero color writes");
        assert_ne!(
            wgpu_backend.physical_tmem().identity(),
            tmem_before,
            "clipped-only load-bearing packet must still advance physical TMEM state"
        );

        let ref_logical: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();
        assert!(
            ref_logical.iter().all(|&b| b == 0xA5),
            "reference must leave the un-cleared color buffer untouched"
        );
        assert_eq!(
            &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES],
            &ref_logical[..],
            "wgpu guest RDRAM must stay byte-identical to reference"
        );
        let has_resident = wgpu_backend
            .color_targets()
            .is_some_and(|reg| reg.residents().iter().any(|r| r.key().address().get() == CBUF_ADDR));
        assert!(
            !has_resident,
            "no color resident should be published when every texrect clipped away and no clear ran"
        );

        // Follow-up load-free packet sampling tile 0 proves the committed TMEM holds
        // the exact texels loaded by the clipped-only packet above.
        let mut followup_setup = Rdp::new(W, H).combine((0x88_7f10, 0x88fc_f279));
        followup_setup.other_mode_high = (6 << 9) | 0xf0;
        // Reset the scissor before clearing so the clear covers the full target
        // (zero seed reads and zero TMEM loads).
        let mut followup = set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16).to_vec();
        followup.extend(followup_setup.clear_words());
        followup.extend(followup_setup.draw_words());
        followup.extend(texrect_1x([2, 1, 6, 3])); // 4x2 visible texrect sampling tile 0

        run_ref_packet(
            &mut ref_backend,
            &mut ref_rdram,
            &followup,
            "load-bearing-clipped-only-tmem-followup",
        );
        let (followup_reads, followup_color_bytes, followup_ranges) = run_wgpu_packet(
            &mut wgpu_backend,
            &mut session,
            &mut wgpu_rdram,
            followup,
            "load-bearing-clipped-only-tmem-followup",
        );
        assert_eq!(
            followup_reads, 0,
            "follow-up packet must be load-free so it proves committed TMEM came from packet 1"
        );
        assert_eq!(followup_color_bytes, TARGET_BYTES as u64 + 16);
        assert_eq!(
            followup_ranges,
            vec![
                (CBUF_ADDR, TARGET_BYTES as u32),
                (CBUF_ADDR + 36, 8),
                (CBUF_ADDR + 68, 8),
            ]
        );
        let followup_ref: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();
        let unchanged = followup_ref
            .chunks_exact(2)
            .filter(|pixel| *pixel == CLEAR_COLOR_RGBA16.to_be_bytes())
            .count();
        assert_eq!(
            unchanged,
            (TARGET_BYTES - 16) / 2,
            "follow-up visible draw must paint all 8 texels from packet 1's committed TMEM"
        );
        let followup_resident = wgpu_backend
            .color_targets()
            .expect("follow-up clear+draw published color resident")
            .residents()
            .iter()
            .find(|r| r.key().address().get() == CBUF_ADDR)
            .expect("color buffer resident present")
            .device_bytes()
            .device_bytes();
        assert_eq!(followup_resident, &followup_ref[..]);
        assert_eq!(
            &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES],
            &followup_ref[..]
        );
    }
}

#[test]
fn texrect_clipping_without_loads_preserves_the_zero_height_refusal() {
    let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
    configure_extent(&mut backend, 16, 8);
    let mut words = Rdp::new(16, 8).draw_words();
    words.extend([word(0x2d, 0), (64 << 12) | 4]);
    // Two rows starting at y = 2, entirely below the scissor.
    words.extend([word(0x24, (16 << 12) | 16), 8, 0, 1024 << 16]);

    let writes = publish_packet(&mut backend, &mut session, words.clone(), &[])
        .expect("a scissored-away texrect needs neither a bound tile nor a seeded target");
    assert!(writes.is_empty());

    backend.resize(16, 0);
    let error = publish_packet(&mut backend, &mut session, words, &[])
        .expect_err("a texrect targeting a zero-height color image must be refused");
    assert!(
        error.ends_with("color-target extent is empty: 16x0"),
        "{error}"
    );
}

/// Cross-backend differential Z-buffer matrix: drives identical multi-packet
/// and single-packet depth-buffered raw-DPC triangle streams (`0x09` `TRI_Z`)
/// through BOTH `fn64_render_reference::ReferenceBackend` and `WgpuBackend`
/// and asserts 100% byte-for-byte color framebuffer parity across:
/// - in-packet `SetColorImage(ZBUF)` + `FillRectangle(0xfffcfffc)` Z-clear
///   followed by `G_ZS_PIXEL` near-over-far and far-over-near draws,
/// - per-pixel `dzdx` Z-plane gradient split against a straddling flat draw,
/// - multi-packet durable `SetZImage` persistence across a 2-run frame and
///   next-frame Z-clear invalidation (both single-packet and `execute_raw_dpc_task_batch`),
/// - linear Z addressing across color widths within a packet and across packets,
/// - partial-rectangle `FillRectangle` Z-clear coherence (`sync_on_color_write_rect`), and
/// - `ZMODE_OPA`, `ZMODE_INTER` (non-wrapping), `ZMODE_XLU`, and `ZMODE_DEC`.
#[test]
fn cross_backend_differential_depth_buffered_triangles_and_z_persistence() {
    use fn64_render::RenderConfig;

    const W: u32 = 16;
    const H: u32 = 8;
    const ZBUF_ADDR: u32 = 0x1800;
    const CBUF_ADDR: u32 = TARGET_ADDRESS; // 0x2000
    const TARGET_BYTES: usize = (W * H * 2) as usize;
    const BG_RGBA16: u16 = 0x0001; // black with alpha=1
    const RED_RGBA8: u32 = 0xf800_00ff;
    const GREEN_RGBA8: u32 = 0x00f8_00ff;
    const BLUE_RGBA8: u32 = 0x0000_f8ff;

    fn set_color_image_words(addr: u32, width: u32) -> [u32; 2] {
        [
            (0x3fu32 << 24) | (0 << 21) | (2 << 19) | (width - 1),
            addr,
        ]
    }
    fn set_z_image_words(addr: u32) -> [u32; 2] {
        [0x3eu32 << 24, addr]
    }
    fn set_fill_color_words(color: u32) -> [u32; 2] {
        [0x37u32 << 24, color]
    }
    fn set_prim_color_words(rgba8: u32) -> [u32; 2] {
        [0x3au32 << 24, rgba8]
    }
    fn set_combine_primitive() -> [u32; 2] {
        // 1-cycle G_CC_PRIMITIVE in both cycle slots: (0 - 0) * 0 + PRIMITIVE (color & alpha).
        [(0x3Cu32 << 24) | 0x00FF_FFFF, 0xFFFD_F6DB]
    }
    fn set_other_modes_fill() -> [u32; 2] {
        // CycleType::Fill (bits 53:52 = 3 => high 0x0030_0000)
        [0x2f30_0000, 0x0000_0000]
    }
    fn set_other_modes_1cycle_z(z_cmp: bool, z_upd: bool, z_mode: u32, im_rd: bool) -> [u32; 2] {
        // Standard opaque blender cycle (G_RM_OPA_SURF / G_RM_ZB_OPA_SURF) + requested Z mode.
        let mut lo = 0x0F0A_0000 | ((z_mode & 3) << 10);
        if z_cmp {
            lo |= 1 << 4;
        }
        if z_upd {
            lo |= 1 << 5;
        }
        if im_rd {
            // Hardware opaque IM_RD modes (G_RM_ZB_OPA_SURF / G_RM_AA_ZB_OPA_SURF)
            // set ALPHA_CVG_SEL (bit 13) alongside IM_RD (bit 6).
            lo |= (1 << 6) | (1 << 13);
        }
        // 1-cycle, G_ZS_PIXEL (bit 2 = 0), no force blend.
        [0x2f00_0000, lo]
    }
    fn set_scissor_words(w: u32, h: u32) -> [u32; 2] {
        [0x2du32 << 24, ((w * 4) << 12) | (h * 4)]
    }
    fn fill_full_words(w: u32, h: u32) -> [u32; 2] {
        let lrx = (w - 1) * 4;
        let lry = (h - 1) * 4;
        [(0x36u32 << 24) | (lrx << 12) | lry, 0]
    }
    fn tri_z_box(x0: u32, x1: u32, y0: u32, y1: u32, z: i32, dzdx: i32, dzde: i32, dzdy: i32) -> Vec<u32> {
        let yh = y0 * 4;
        let yl = y1 * 4;
        // Two right-angled triangles covering [x0, x1) x [y0, y1) with left-major edge at x0.
        let mut out = Vec::with_capacity(24);
        // Upper-left half: left-major xh=x0, xm=x1, dxmdy=0, ym=yl, xl=x1
        out.extend([
            (0x09u32 << 24) | (1 << 23) | yl,
            (yl << 16) | yh,
            x1 << 16,
            0,
            x0 << 16,
            0,
            x1 << 16,
            0,
            z as u32,
            dzdx as u32,
            dzde as u32,
            dzdy as u32,
        ]);
        out
    }

    let run_sequence = |name: &str, packets: &[Vec<u32>]| -> Vec<Vec<u8>> {
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();

        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        wgpu_backend.disable_gpu_triangle_draw_for_test();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let mut ref_frames = Vec::with_capacity(packets.len());

        for (packet_index, words) in packets.iter().enumerate() {
            // Reference lane
            let start = COMMAND_START;
            let end = start + (words.len() * 4) as u32;
            for (i, &w) in words.iter().enumerate() {
                let off = start as usize + i * 4;
                ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
            }
            ref_backend
                .process_rdp_commands(&mut ref_rdram, start, end, CBUF_ADDR, true)
                .unwrap_or_else(|e| panic!("[{name} pkt#{packet_index}] reference failed: {e}"));
            let ref_color: Vec<u8> = (0..TARGET_BYTES)
                .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
                .collect();

            // Wgpu lane
            let request = session.plan_request(capture(words.clone()));
            let planned = wgpu_backend
                .plan_raw_dpc(request)
                .unwrap_or_else(|e| panic!("[{name} pkt#{packet_index}] wgpu plan failed: {e}"));
            let read_capture = DeferredGuestReadCapture::new(
                planned
                    .guest_read_plan()
                    .reads()
                    .iter()
                    .map(|read| {
                        let s = read.range().start().get() as usize;
                        let l = read.range().len() as usize;
                        CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                    })
                    .collect(),
            );
            let bound = session
                .finalize_and_submit(planned, read_capture)
                .unwrap();
            let submission = bound.submission();
            let prepared = wgpu_backend
                .execute_raw_dpc(bound)
                .unwrap_or_else(|e| panic!("[{name} pkt#{packet_index}] wgpu execute failed: {e}"));
            let staged = wgpu_backend.staged_guest_render_target_writes(submission);
            let staged_ranges: Vec<_> = staged
                .iter()
                .map(|write| {
                    let fn64_render_ir::ResourceRegion::Rdram { range, .. } =
                        write.access().region()
                    else {
                        panic!("expected RDRAM write");
                    };
                    range
                })
                .collect();
            let committed = session
                .commit_guest_render_target_writes(prepared, staged)
                .unwrap();
            let payloads = wgpu_backend.committed_guest_render_target_bytes(submission);
            for (range, bytes) in staged_ranges.iter().zip(payloads.iter()) {
                let s = range.start().get() as usize;
                let l = range.len() as usize;
                wgpu_rdram[s..s + l].copy_from_slice(bytes);
            }
            let mut fabric = admitted_fabric();
            let token = fabric.pending_dpc_submission().unwrap().token;
            let ready = fabric.prepare_dpc_commit(token).unwrap();
            let capsule = session.seal_publication(committed, ready).unwrap();
            let _ = wgpu_backend.publish_raw_dpc(capsule);

            let wgpu_color = &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES];
            assert_eq!(
                wgpu_color,
                &ref_color[..],
                "[{name} pkt#{packet_index}] WgpuBackend color buffer diverged from ReferenceBackend"
            );
            ref_frames.push(ref_color);
        }
        ref_frames
    };

    // Index8 cannot store the four-sample coverage from the first
    // packet. Full memory coverage on reload lets CLR_ON_CVG wrap.
    {
        let draw = |color, flags: u32| {
            let mut p = Vec::new();
            p.extend(set_scissor_words(W, H));
            p.extend([(0x3f << 24) | (4 << 21) | (1 << 19) | (W - 1), CBUF_ADDR]);
            p.extend(set_combine_primitive());
            p.extend(set_prim_color_words(color));
            p.extend([0x2f00_00f0, 0x0f0a_5100 | flags]); // CVG_X_ALPHA, CVG_DST_WRAP
            p.extend([0x3601_0010, 0]);
            p
        };
        let frames = run_sequence(
            "intensity-coverage-reload",
            &[draw(0x7000_0080, 0), draw(0xb000_0080, 0xc0)],
        );
        assert_eq!(frames[0][0], 0x70);
        assert_eq!(frames[1][0], 0xb0);
    }

    // A later, shorter target supersedes the first before either member
    // publishes. Capturing guest seeds cannot see this in-flight GPU fill.
    #[cfg(feature = "host-gpu-tests")]
    {
        let (mut backend, mut session) = WgpuBackend::try_new_with_knobs(&crate::WgpuKnobs {
            dpc_readback_mode: crate::DpcReadbackMode::DeferredGpuResident,
            ..Default::default()
        })
        .unwrap();
        configure_extent(&mut backend, W, H);
        let requests = [(2 << 19, 0x1235_1235), ((4 << 21) | (1 << 19), 0x7878_7878)]
            .into_iter()
            .map(|(layout, color)| {
                let mut words = Vec::new();
                words.extend(set_scissor_words(W, H));
                words.extend(set_other_modes_fill());
                words.extend([(0x3f << 24) | layout | (W - 1), CBUF_ADDR]);
                words.extend(set_fill_color_words(color));
                words.extend(fill_full_words(W, H));
                session.plan_request(capture(words))
            })
            .collect();
        let planned = backend.plan_raw_dpc_task_batch(requests).unwrap();
        let bounds = planned
            .into_iter()
            .map(|member| {
                let reads = member
                    .guest_read_plan()
                    .reads()
                    .iter()
                    .map(|read| {
                        CapturedGuestRead::try_new(*read, vec![0; read.range().len() as usize])
                            .unwrap()
                    })
                    .collect();
                session
                    .finalize_and_submit(member, DeferredGuestReadCapture::new(reads))
                    .unwrap()
            })
            .collect();
        let mut bytes = vec![0; TARGET_BYTES];
        for member in backend.execute_raw_dpc_task_batch(bounds).unwrap() {
            let id = member.submission();
            let writes = backend.staged_guest_render_target_writes(id);
            let committed = session
                .commit_guest_render_target_writes(member, writes)
                .unwrap();
            for payload in backend.committed_guest_render_target_bytes(id) {
                bytes[..payload.len()].copy_from_slice(&payload);
            }
            let mut fabric = admitted_fabric();
            let token = fabric.pending_dpc_submission().unwrap().token;
            let ready = fabric.prepare_dpc_commit(token).unwrap();
            backend.publish_raw_dpc(session.seal_publication(committed, ready).unwrap());
        }
        assert_eq!(&bytes[..128], &[0x78; 128]);
        assert_eq!(&bytes[128..], &[0x12, 0x35].repeat(64));
    }

    // Case 1: In-packet FillRectangle Z-clear (0xfffcfffc) + G_ZS_PIXEL near-over-far and far-over-near.
    {
        let mut p = Vec::new();
        p.extend(set_scissor_words(W, H));
        p.extend(set_z_image_words(ZBUF_ADDR));
        p.extend(set_other_modes_fill());
        p.extend(set_color_image_words(ZBUF_ADDR, W));
        p.extend(set_fill_color_words(0xfffc_fffc));
        p.extend(fill_full_words(W, H));
        p.extend(set_color_image_words(CBUF_ADDR, W));
        p.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p.extend(fill_full_words(W, H));
        p.extend(set_combine_primitive());
        p.extend(set_other_modes_1cycle_z(true, true, 0, true));
        // Far red box [2..14, 1..7] at z=0x5000
        p.extend(set_prim_color_words(RED_RGBA8));
        p.extend(tri_z_box(2, 14, 1, 7, 0x5000 << 16, 0, 0, 0));
        // Nearer green box [4..10, 2..6] at z=0x2000 -> must overwrite red
        p.extend(set_prim_color_words(GREEN_RGBA8));
        p.extend(tri_z_box(4, 10, 2, 6, 0x2000 << 16, 0, 0, 0));
        // Farther blue box [4..12, 2..6] at z=0x6000 -> rejected over both green and red
        p.extend(set_prim_color_words(BLUE_RGBA8));
        p.extend(tri_z_box(4, 12, 2, 6, 0x6000 << 16, 0, 0, 0));
        let frames = run_sequence("zclear-near-far-opaque", &[p]);
        // Non-vacuity: pixel (3, 2) is red (0xf801), pixel (5, 3) is green (0x07c1), pixel (0, 0) is bg.
        let px = |x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([frames[0][off], frames[0][off + 1]])
        };
        assert_eq!(px(0, 0), BG_RGBA16);
        assert_eq!(px(3, 2), 0xf801);
        assert_eq!(px(5, 3), 0x07c1);
    }

    // Case 2: Per-pixel Z-plane gradient split (dzdx != 0) overlapped by a straddling flat Z.
    {
        let mut p = Vec::new();
        p.extend(set_scissor_words(W, H));
        p.extend(set_z_image_words(ZBUF_ADDR));
        p.extend(set_other_modes_fill());
        p.extend(set_color_image_words(ZBUF_ADDR, W));
        p.extend(set_fill_color_words(0xfffc_fffc));
        p.extend(fill_full_words(W, H));
        p.extend(set_color_image_words(CBUF_ADDR, W));
        p.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p.extend(fill_full_words(W, H));
        p.extend(set_combine_primitive());
        p.extend(set_other_modes_1cycle_z(true, true, 0, false));
        // Sloped green box [2..12, 1..7]: starts at z=0x2000, increases +0x0400 per pixel.
        p.extend(set_prim_color_words(GREEN_RGBA8));
        p.extend(tri_z_box(2, 12, 1, 7, 0x2000 << 16, 0x0400 << 16, 0, 0));
        // Flat red box [2..12, 1..7] at z=0x3300 (with ZMODE_OPA delta_z=0x2000):
        // loses on x=2..5, wins on x=6..11 across both top-left and center sample points.
        p.extend(set_prim_color_words(RED_RGBA8));
        p.extend(tri_z_box(2, 12, 1, 7, 0x3300 << 16, 0, 0, 0));
        let frames = run_sequence("pixel-zplane-gradient-split", &[p]);
        let px = |x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([frames[0][off], frames[0][off + 1]])
        };
        assert_eq!(px(3, 3), 0x07c1, "left side of gradient must keep green");
        assert_eq!(px(9, 3), 0xf801, "right side of gradient must take red");
    }

    // Case 3: Multi-packet durable SetZImage persistence + next-frame Z-clear (SM64 2-run FIFO).
    {
        // Packet 1: clear Z + clear color + draw mid-depth green box at z=0x3000 (no FullSync needed, but ends cleanly).
        let mut p1 = Vec::new();
        p1.extend(set_scissor_words(W, H));
        p1.extend(set_z_image_words(ZBUF_ADDR));
        p1.extend(set_other_modes_fill());
        p1.extend(set_color_image_words(ZBUF_ADDR, W));
        p1.extend(set_fill_color_words(0xfffc_fffc));
        p1.extend(fill_full_words(W, H));
        p1.extend(set_color_image_words(CBUF_ADDR, W));
        p1.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p1.extend(fill_full_words(W, H));
        p1.extend(set_combine_primitive());
        p1.extend(set_other_modes_1cycle_z(true, true, 0, true));
        p1.extend(set_prim_color_words(GREEN_RGBA8));
        p1.extend(tri_z_box(2, 14, 1, 7, 0x3000 << 16, 0, 0, 0));

        // Packet 2: inherits durable SetZImage + SetColorImage + persisted Z from Packet 1.
        let mut p2 = Vec::new();
        // Farther red at z=0x5000 must be rejected across the packet boundary.
        p2.extend(set_prim_color_words(RED_RGBA8));
        p2.extend(tri_z_box(2, 14, 1, 7, 0x5000 << 16, 0, 0, 0));
        // Nearer blue at z=0x1000 on [6..10, 2..6] must win.
        p2.extend(set_prim_color_words(BLUE_RGBA8));
        p2.extend(tri_z_box(6, 10, 2, 6, 0x1000 << 16, 0, 0, 0));

        // Packet 3 (next frame): re-clears ZBUF to 0xfffc, then draws far red at z=0x5000 -> must now win!
        let mut p3 = Vec::new();
        p3.extend(set_other_modes_fill());
        p3.extend(set_color_image_words(ZBUF_ADDR, W));
        p3.extend(set_fill_color_words(0xfffc_fffc));
        p3.extend(fill_full_words(W, H));
        p3.extend(set_color_image_words(CBUF_ADDR, W));
        p3.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p3.extend(fill_full_words(W, H));
        p3.extend(set_combine_primitive());
        p3.extend(set_other_modes_1cycle_z(true, true, 0, true));
        p3.extend(set_prim_color_words(RED_RGBA8));
        p3.extend(tri_z_box(2, 14, 1, 7, 0x5000 << 16, 0, 0, 0));

        // A field-only depth clear must not reload the skipped rows from
        // the old colour resident over the previous packet's triangle Z.
        for mode in [2, 3] {
            let mut scissor = set_scissor_words(W, H);
            scissor[1] |= mode << 24;
            let mut clear = scissor.to_vec();
            clear.extend(set_z_image_words(ZBUF_ADDR));
            clear.extend(set_other_modes_fill());
            clear.extend(set_color_image_words(ZBUF_ADDR, W));
            clear.extend(set_fill_color_words(0xfffc_fffc));
            clear.extend(fill_full_words(W, H));

            let mut probe = set_scissor_words(W, H).to_vec();
            probe.extend(set_color_image_words(CBUF_ADDR, W));
            probe.extend(set_z_image_words(ZBUF_ADDR));
            probe.extend(set_combine_primitive());
            probe.extend(set_other_modes_1cycle_z(true, true, 0, true));
            probe.extend(set_prim_color_words(RED_RGBA8));
            probe.extend(tri_z_box(2, 14, 1, 7, 0x5000 << 16, 0, 0, 0));
            let frames = run_sequence("field-depth-clear", &[p1.clone(), clear, probe]);
            for y in 1..7 {
                let off = ((y * W + 3) * 2) as usize;
                let expected: u16 = if y % 2 == mode & 1 { 0xf801 } else { 0x07c1 };
                assert_eq!(&frames[2][off..off + 2], &expected.to_be_bytes(), "mode {mode} y {y}");
            }
        }

        let frames = run_sequence("multi-packet-z-persistence-and-reclear", &[p1, p2, p3]);
        let px = |frame: usize, x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([frames[frame][off], frames[frame][off + 1]])
        };
        assert_eq!(px(1, 3, 3), 0x07c1, "pkt2 far red must not overwrite pkt1 green");
        assert_eq!(px(1, 7, 3), 0x003f, "pkt2 near blue must overwrite pkt1 green");
        assert_eq!(px(2, 7, 3), 0xf801, "pkt3 Z-clear must let far red pass");
    }

    // Case 4: DepthMode dispatch (ZMODE_DEC, ZMODE_XLU, ZMODE_INTER with IM_RD clear).
    {
        let mut p = Vec::new();
        p.extend(set_scissor_words(W, H));
        p.extend(set_z_image_words(ZBUF_ADDR));
        p.extend(set_other_modes_fill());
        p.extend(set_color_image_words(ZBUF_ADDR, W));
        p.extend(set_fill_color_words(0xfffc_fffc));
        p.extend(fill_full_words(W, H));
        p.extend(set_color_image_words(CBUF_ADDR, W));
        p.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p.extend(fill_full_words(W, H));
        p.extend(set_combine_primitive());
        // Base green on [2..10, 1..7] at z=0x3000 (ZMODE_OPA, IM_RD=0).
        p.extend(set_other_modes_1cycle_z(true, true, 0, false));
        p.extend(set_prim_color_words(GREEN_RGBA8));
        p.extend(tri_z_box(2, 10, 1, 7, 0x3000 << 16, 0, 0, 0));
        // ZMODE_XLU (mode 2) tied at z=0x3000 on [2..6, 1..7]: strict in_front rejects tie.
        p.extend(set_other_modes_1cycle_z(true, false, 2, false));
        p.extend(set_prim_color_words(RED_RGBA8));
        p.extend(tri_z_box(2, 6, 1, 7, 0x3000 << 16, 0, 0, 0));
        // ZMODE_DEC (mode 3) coplanar at z=0x3000 on [6..14, 1..7]: passes over green [6..10], rejects over clear [10..14].
        p.extend(set_other_modes_1cycle_z(true, false, 3, false));
        p.extend(set_prim_color_words(BLUE_RGBA8));
        p.extend(tri_z_box(6, 14, 1, 7, 0x3000 << 16, 0, 0, 0));
        // ZMODE_INTER (mode 1, IM_RD=0) tied at z=0x3000 on [2..5, 1..4]: memory
        // coverage reads as 8, so the fragment wraps and the strict front test
        // (paraLLEl-RDP depth_test.h `overflow ? front : nearer`) rejects the tie.
        p.extend(set_other_modes_1cycle_z(true, false, 1, false));
        p.extend(set_prim_color_words(RED_RGBA8));
        p.extend(tri_z_box(2, 5, 1, 4, 0x3000 << 16, 0, 0, 0));
        let frames = run_sequence("zmode-opa-xlu-dec-inter", &[p]);
        let px = |x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([frames[0][off], frames[0][off + 1]])
        };
        assert_eq!(px(3, 5), 0x07c1, "ZMODE_XLU tie must reject (keep green)");
        assert_eq!(px(7, 3), 0x003f, "ZMODE_DEC coplanar over surface must pass (blue)");
        assert_eq!(px(11, 3), BG_RGBA16, "ZMODE_DEC over cleared max-Z must reject (bg)");
        assert_eq!(
            px(3, 2),
            0x07c1,
            "ZMODE_INTER wrapping tie must reject (keep green)"
        );
    }

    // Case 5: Partial-rectangle Z-clear invalidates only the cleared sub-rect and preserves the rest.
    {
        let mut p1 = Vec::new();
        p1.extend(set_scissor_words(W, H));
        p1.extend(set_z_image_words(ZBUF_ADDR));
        p1.extend(set_other_modes_fill());
        p1.extend(set_color_image_words(ZBUF_ADDR, W));
        p1.extend(set_fill_color_words(0xfffc_fffc));
        p1.extend(fill_full_words(W, H));
        p1.extend(set_color_image_words(CBUF_ADDR, W));
        p1.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p1.extend(fill_full_words(W, H));
        p1.extend(set_combine_primitive());
        p1.extend(set_other_modes_1cycle_z(true, true, 0, true));
        // Near green across [2..14, 1..7] at z=0x2000.
        p1.extend(set_prim_color_words(GREEN_RGBA8));
        p1.extend(tri_z_box(2, 14, 1, 7, 0x2000 << 16, 0, 0, 0));

        // Packet 2: FillRectangle clears ONLY [8..13, 2..5] of ZBUF back to 0xfffc, then draws far red at z=0x5000.
        // Red must overwrite ONLY inside [8..14, 2..6] and remain rejected on [2..8, 1..7].
        let mut p2 = Vec::new();
        p2.extend(set_other_modes_fill());
        p2.extend(set_color_image_words(ZBUF_ADDR, W));
        p2.extend(set_fill_color_words(0xfffc_fffc));
        p2.extend([
            (0x36u32 << 24) | ((13 * 4) << 12) | (5 * 4),
            ((8 * 4) << 12) | (2 * 4),
        ]);
        p2.extend(set_color_image_words(CBUF_ADDR, W));
        p2.extend(set_combine_primitive());
        p2.extend(set_other_modes_1cycle_z(true, true, 0, true));
        p2.extend(set_prim_color_words(RED_RGBA8));
        p2.extend(tri_z_box(2, 14, 1, 7, 0x5000 << 16, 0, 0, 0));

        let frames = run_sequence("partial-rect-z-clear-coherence", &[p1, p2]);
        let px = |x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([frames[1][off], frames[1][off + 1]])
        };
        assert_eq!(px(4, 3), 0x07c1, "uncleared left region must retain near green");
        assert_eq!(px(10, 3), 0xf801, "partially Z-cleared right region must accept far red");
    }

    // Case 6: 2-run single `execute_raw_dpc_task_batch` (SM64's exact 2-run frame FIFO path).
    {
        let mut p1 = Vec::new();
        p1.extend(set_scissor_words(W, H));
        p1.extend(set_z_image_words(ZBUF_ADDR));
        p1.extend(set_other_modes_fill());
        p1.extend(set_color_image_words(ZBUF_ADDR, W));
        p1.extend(set_fill_color_words(0xfffc_fffc));
        p1.extend(fill_full_words(W, H));
        p1.extend(set_color_image_words(CBUF_ADDR, W));
        p1.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p1.extend(fill_full_words(W, H));
        p1.extend(set_combine_primitive());
        p1.extend(set_other_modes_1cycle_z(true, true, 0, true));
        p1.extend(set_prim_color_words(GREEN_RGBA8));
        p1.extend(tri_z_box(2, 14, 1, 7, 0x3000 << 16, 0, 0, 0));

        // Run 2 in the SAME task batch: inherits Z buffer from Run 1 via shadow registry.
        let mut p2 = Vec::new();
        p2.extend(set_prim_color_words(RED_RGBA8));
        p2.extend(tri_z_box(2, 14, 1, 7, 0x5000 << 16, 0, 0, 0));
        p2.extend(set_prim_color_words(BLUE_RGBA8));
        p2.extend(tri_z_box(6, 10, 2, 6, 0x1000 << 16, 0, 0, 0));

        // Reference lane
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        for words in [&p1, &p2] {
            let start = COMMAND_START;
            let end = start + (words.len() * 4) as u32;
            for (i, &w) in words.iter().enumerate() {
                let off = start as usize + i * 4;
                ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
            }
            ref_backend
                .process_rdp_commands(&mut ref_rdram, start, end, CBUF_ADDR, true)
                .unwrap();
        }
        let ref_color: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();

        // Wgpu task-batch lane
        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        wgpu_backend.disable_gpu_triangle_draw_for_test();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let requests = vec![session.plan_request(capture(p1)), session.plan_request(capture(p2))];
        let planned = wgpu_backend.plan_raw_dpc_task_batch(requests).unwrap();
        let mut bounds = Vec::with_capacity(planned.len());
        let mut submissions = Vec::with_capacity(planned.len());
        for member in planned {
            let read_capture = DeferredGuestReadCapture::new(
                member
                    .guest_read_plan()
                    .reads()
                    .iter()
                    .map(|read| {
                        let s = read.range().start().get() as usize;
                        let l = read.range().len() as usize;
                        CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                    })
                    .collect(),
            );
            let bound = session.finalize_and_submit(member, read_capture).unwrap();
            submissions.push(bound.submission());
            bounds.push(bound);
        }
        let prepared = wgpu_backend.execute_raw_dpc_task_batch(bounds).unwrap();
        for (idx, member) in prepared.into_iter().enumerate() {
            let submission = submissions[idx];
            let staged = wgpu_backend.staged_guest_render_target_writes(submission);
            let staged_ranges: Vec<_> = staged
                .iter()
                .map(|write| {
                    let fn64_render_ir::ResourceRegion::Rdram { range, .. } =
                        write.access().region()
                    else {
                        panic!("expected RDRAM write");
                    };
                    range
                })
                .collect();
            let committed = session
                .commit_guest_render_target_writes(member, staged)
                .unwrap();
            let payloads = wgpu_backend.committed_guest_render_target_bytes(submission);
            for (range, bytes) in staged_ranges.iter().zip(payloads.iter()) {
                let s = range.start().get() as usize;
                let l = range.len() as usize;
                wgpu_rdram[s..s + l].copy_from_slice(bytes);
            }
            let mut fabric = admitted_fabric();
            let token = fabric.pending_dpc_submission().unwrap().token;
            let ready = fabric.prepare_dpc_commit(token).unwrap();
            let capsule = session.seal_publication(committed, ready).unwrap();
            let _ = wgpu_backend.publish_raw_dpc(capsule);
        }
        let wgpu_color = &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES];
        assert_eq!(
            wgpu_color,
            &ref_color[..],
            "[task-batch-2run-z-persistence] WgpuBackend task batch diverged from ReferenceBackend"
        );
        let px = |x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([ref_color[off], ref_color[off + 1]])
        };
        assert_eq!(px(3, 3), 0x07c1, "task-batch run 2 far red must not overwrite run 1 green");
        assert_eq!(px(7, 3), 0x003f, "task-batch run 2 near blue must overwrite run 1 green");
    }

    // Case 7: Final-run Z-clear in the same packet AFTER depth draws must NOT be overwritten
    // by stale pre-clear `depth_workspace` cells during publication.
    {
        let mut p1 = Vec::new();
        p1.extend(set_scissor_words(W, H));
        p1.extend(set_z_image_words(ZBUF_ADDR));
        p1.extend(set_other_modes_fill());
        p1.extend(set_color_image_words(ZBUF_ADDR, W));
        p1.extend(set_fill_color_words(0xfffc_fffc));
        p1.extend(fill_full_words(W, H));
        p1.extend(set_color_image_words(CBUF_ADDR, W));
        p1.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p1.extend(fill_full_words(W, H));
        p1.extend(set_combine_primitive());
        p1.extend(set_other_modes_1cycle_z(true, true, 0, true));
        // Draw near green at z=0x2000 into CBUF (updates ZBUF in depth_workspace).
        p1.extend(set_prim_color_words(GREEN_RGBA8));
        p1.extend(tri_z_box(2, 14, 1, 7, 0x2000 << 16, 0, 0, 0));
        // NOW clear ZBUF back to 0xfffc as the FINAL run of the SAME packet!
        p1.extend(set_other_modes_fill());
        p1.extend(set_color_image_words(ZBUF_ADDR, W));
        p1.extend(set_fill_color_words(0xfffc_fffc));
        p1.extend(fill_full_words(W, H));

        // Packet 2 switches back to CBUF and draws far red at z=0x5000.
        // Because Packet 1's final run cleared ZBUF to 0xfffc, far red MUST win!
        let mut p2 = Vec::new();
        p2.extend(set_color_image_words(CBUF_ADDR, W));
        p2.extend(set_combine_primitive());
        p2.extend(set_other_modes_1cycle_z(true, true, 0, true));
        p2.extend(set_prim_color_words(RED_RGBA8));
        p2.extend(tri_z_box(2, 14, 1, 7, 0x5000 << 16, 0, 0, 0));

        let frames = run_sequence("final-run-z-clear-does-not-resurrect-stale-depth", &[p1, p2]);
        let px = |frame: usize, x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([frames[frame][off], frames[frame][off + 1]])
        };
        assert_eq!(px(0, 5, 3), 0x07c1, "pkt1 must draw near green into CBUF");
        assert_eq!(
            px(1, 5, 3),
            0xf801,
            "pkt1 final-run Z-clear must survive publication so pkt2 far red wins"
        );
    }

    // Case 8: Depth-compared/updated triangle without SetZImage must refuse by name on both lanes.
    {
        let mut p = Vec::new();
        p.extend(set_scissor_words(W, H));
        p.extend(set_other_modes_fill());
        p.extend(set_color_image_words(CBUF_ADDR, W));
        p.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p.extend(fill_full_words(W, H));
        p.extend(set_combine_primitive());
        p.extend(set_other_modes_1cycle_z(true, true, 0, false));
        p.extend(set_prim_color_words(RED_RGBA8));
        p.extend(tri_z_box(2, 14, 1, 7, 0x3000 << 16, 0, 0, 0));

        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let start = COMMAND_START;
        let end = start + (p.len() * 4) as u32;
        for (i, &w) in p.iter().enumerate() {
            let off = start as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        assert!(
            ref_backend
                .process_rdp_commands(&mut ref_rdram, start, end, CBUF_ADDR, true)
                .is_err(),
            "ReferenceBackend must refuse Z_CMP/Z_UPD without SetZImage"
        );

        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        wgpu_backend.disable_gpu_triangle_draw_for_test();
        configure_extent(&mut wgpu_backend, W, H);
        let request = session.plan_request(capture(p));
        let planned = wgpu_backend.plan_raw_dpc(request).unwrap();
        let bound = session
            .finalize_and_submit(planned, DeferredGuestReadCapture::new(Vec::new()))
            .unwrap();
        let err = wgpu_backend
            .execute_raw_dpc(bound)
            .expect_err("WgpuBackend must refuse Z_CMP/Z_UPD without SetZImage");
        let msg = err.to_string();
        assert!(
            msg.contains("SetZImage"),
            "expected named SetZImage refusal, got: {msg}"
        );
    }

    // Case 9: a wrapping ZMODE_INTER fragment in front and depth-correlated
    // (`farther`) is written without the unpublished interpenetration
    // coverage adjustment, identically on BOTH lanes
    // (docs/HARDWARE-AMBIGUITY.md entry 9). With IM_RD clear memory coverage
    // reads as 8, so every covered pixel wraps.
    {
        let mut p = Vec::new();
        p.extend(set_scissor_words(W, H));
        p.extend(set_z_image_words(ZBUF_ADDR));
        p.extend(set_other_modes_fill());
        p.extend(set_color_image_words(ZBUF_ADDR, W));
        p.extend(set_fill_color_words(0xfffc_fffc));
        p.extend(fill_full_words(W, H));
        p.extend(set_color_image_words(CBUF_ADDR, W));
        p.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p.extend(fill_full_words(W, H));
        p.extend(set_combine_primitive());
        // Base opaque surface at z=0x3000.
        p.extend(set_other_modes_1cycle_z(true, true, 0, false));
        p.extend(set_prim_color_words(GREEN_RGBA8));
        p.extend(tri_z_box(2, 14, 1, 7, 0x3000 << 16, 0, 0, 0));
        // ZMODE_INTER (mode 1), IM_RD=0, rising through the surface: the last
        // pixel in front of it is within one step, and the step is within
        // DeltaZ, so that pixel is in front and `farther`.
        p.extend(set_other_modes_1cycle_z(true, true, 1, false));
        p.extend(set_prim_color_words(RED_RGBA8));
        p.extend(tri_z_box(2, 14, 1, 7, 0x2c00 << 16, 0x0400 << 16, 0, 0));
        let frames = run_sequence("zmode-inter-front-and-farther", &[p]);
        let px = |x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([frames[0][off], frames[0][off + 1]])
        };
        assert_eq!(px(2, 3), 0xf801, "in front and farther: written (red)");
        assert_eq!(px(3, 3), 0x07c1, "the tie is not in front: rejected (green)");
        assert_eq!(px(10, 3), 0x07c1, "behind: rejected (green)");
    }

    #[cfg(feature = "host-gpu-tests")]
    let deferred_backend = || {
        let (mut backend, session) = WgpuBackend::try_new_with_knobs(&crate::WgpuKnobs {
            dpc_readback_mode: crate::DpcReadbackMode::DeferredGpuResident,
            ..Default::default()
        })
        .unwrap();
        configure_extent(&mut backend, W, H);
        (backend, session)
    };

    #[cfg(feature = "host-gpu-tests")]
    fn publish_batch(
        backend: &mut WgpuBackend,
        session: &mut RawDpcAbiSession,
        packets: &[Vec<u32>],
        rdram: &mut [u8],
    ) {
        let requests = packets
            .iter()
            .map(|words| session.plan_request(capture(words.clone())))
            .collect();
        let planned = backend.plan_raw_dpc_task_batch(requests).unwrap();
        let bounds = planned
            .into_iter()
            .map(|member| {
                let reads = member
                    .guest_read_plan()
                    .reads()
                    .iter()
                    .map(|read| {
                        let bytes = vec![0; read.range().len() as usize];
                        CapturedGuestRead::try_new(*read, bytes).unwrap()
                    })
                    .collect();
                session
                    .finalize_and_submit(member, DeferredGuestReadCapture::new(reads))
                    .unwrap()
            })
            .collect();
        for member in backend.execute_raw_dpc_task_batch(bounds).unwrap() {
            let writes = backend.staged_guest_render_target_writes(member.submission());
            let payloads = backend.committed_guest_render_target_bytes(member.submission());
            for (write, bytes) in writes.iter().zip(&payloads) {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("expected RDRAM write");
                };
                fn64_runtime::RdramViewMut::from_storage(rdram).write_logical_bytes(
                    fn64_runtime::RdramAddr::from_offset(range.start().get()),
                    bytes,
                );
            }
            let committed = session
                .commit_guest_render_target_writes(member, writes)
                .unwrap();
            let mut fabric = admitted_fabric();
            let token = fabric.pending_dpc_submission().unwrap().token;
            let ready = fabric.prepare_dpc_commit(token).unwrap();
            backend.publish_raw_dpc(session.seal_publication(committed, ready).unwrap());
        }
    }

    // #403. The last four rows of RDRAM hold a short color target.
    // Its near draw must see the full Z clear and update only the prefix.
    {
        let short_addr = LAYOUT_BYTES - W * (H / 2) * 2;
        let mode = [0x2f00_0030, 0x0030 | (2 << 8)];
        let mut clear = set_scissor_words(W, H).to_vec();
        clear.extend(set_z_image_words(ZBUF_ADDR));
        clear.extend(set_other_modes_fill());
        clear.extend(set_color_image_words(ZBUF_ADDR, W));
        clear.extend(set_fill_color_words(0xfffc_fffc));
        clear.extend(fill_full_words(W, H));

        let draw = |addr, rows, color, z| {
            let mut p = set_scissor_words(W, H).to_vec();
            p.extend(set_z_image_words(ZBUF_ADDR));
            p.extend(set_color_image_words(addr, W));
            p.extend(set_combine_primitive());
            p.extend(mode);
            p.extend(set_prim_color_words(color));
            p.extend(tri_z_box(0, W, 0, rows, z, 0, 0, 0));
            p
        };
        let near = draw(short_addr, H / 2, GREEN_RGBA8, 0x2000 << 16);
        let far = draw(CBUF_ADDR, H, RED_RGBA8, 0x5000 << 16);
        let split = [clear, near, far];
        let together = [split.concat()];
        for packets in [&together[..], &split[..]] {
            let frames = run_sequence("short-color-full-z", packets);
            let last = frames.last().unwrap();
            assert_eq!(&last[..2], &[0, 0], "near prefix hides far draw");
            assert_eq!(
                &last[TARGET_BYTES - 2..],
                &[0xf8, 1],
                "Z clear preserved beyond prefix"
            );
        }

        #[cfg(feature = "host-gpu-tests")]
        {
            use crate::targets::rdp_raster::ZBufferKey;

            let extent = crate::targets::ColorTargetExtent::try_new(W, H).unwrap();
            let zk = ZBufferKey::try_new(
                fn64_render_ir::PhysicalAddress::try_new(ZBUF_ADDR).unwrap(),
                extent,
            )
            .unwrap();
            let sync = |backend: &mut WgpuBackend, rdram: &mut Vec<u8>, addr| {
                let range =
                    fn64_render_ir::PhysicalRange::try_new(addr, addr + TARGET_BYTES as u32)
                        .unwrap();
                backend
                    .sync_gpu_resident_rdram_range(range, rdram)
                    .unwrap();
                let mut bytes = [0; TARGET_BYTES];
                fn64_runtime::RdramView::from_storage(rdram)
                    .copy_logical_bytes(fn64_runtime::RdramAddr::from_offset(addr), &mut bytes);
                bytes
            };
            let depth = |backend: &WgpuBackend| {
                let registry = backend.color_targets().unwrap();
                let cells = registry.depth_surface(ZBUF_ADDR, extent).unwrap();
                (cells[0].z, cells[cells.len() - 1].z)
            };

            // A deferred clear consumed by the short draw must not replay
            // over the resulting Z surface when RDRAM catches up.
            let (mut backend, mut session) = deferred_backend();
            let mut rdram = vec![0; LAYOUT_BYTES as usize];
            publish_batch(&mut backend, &mut session, &split[..2], &mut rdram);
            let before = depth(&backend);
            let clear_bytes = sync(&mut backend, &mut rdram, ZBUF_ADDR);
            assert!(before.0 < before.1);
            assert_eq!(depth(&backend), before);
            assert!(clear_bytes[..2] < clear_bytes[TARGET_BYTES - 2..]);

            // The short draw reads the wide GPU attachment before either
            // member publishes. Both parts must reach RDRAM.
            let wide = [
                split[0].clone(),
                draw(CBUF_ADDR, H, BLUE_RGBA8, 0x6000 << 16),
            ]
            .concat();
            let (mut backend, mut session) = deferred_backend();
            let mut rdram = vec![0; LAYOUT_BYTES as usize];
            publish_batch(
                &mut backend,
                &mut session,
                &[wide.clone(), split[1].clone()],
                &mut rdram,
            );
            let bytes = sync(&mut backend, &mut rdram, ZBUF_ADDR);
            assert!(bytes[..2] < bytes[TARGET_BYTES - 2..]);

            // A partial clear consumes GPU Z too, but stages no depth draw.
            let mut tail = split[0].clone();
            *tail.last_mut().unwrap() = H / 2 * 4;
            let (mut backend, mut session) = deferred_backend();
            let mut rdram = vec![0; LAYOUT_BYTES as usize];
            publish_batch(&mut backend, &mut session, &[wide, tail], &mut rdram);
            let tail_bytes = sync(&mut backend, &mut rdram, ZBUF_ADDR);
            let (front, back) = depth(&backend);
            assert!(front < back, "partial clear discarded earlier GPU depth");
            assert!(tail_bytes[..2] < tail_bytes[TARGET_BYTES - 2..]);

            // A batch clear supersedes the committed attachment before
            // the far draw can reuse it.
            let (mut backend, mut session) = deferred_backend();
            let wide_near = [
                split[0].clone(),
                draw(CBUF_ADDR, H, GREEN_RGBA8, 0x2000 << 16),
            ]
            .concat();
            publish_packet(
                &mut backend,
                &mut session,
                wide_near,
                &[vec![0; TARGET_BYTES]],
            )
            .unwrap();
            assert!(backend.gpu_rdp_z_host_sync_state(zk).is_some());
            let mut rdram = vec![0; LAYOUT_BYTES as usize];
            publish_batch(
                &mut backend,
                &mut session,
                &[split[0].clone(), split[2].clone()],
                &mut rdram,
            );
            let color = sync(&mut backend, &mut rdram, CBUF_ADDR);
            assert_eq!(&color[..2], &[0xf8, 1]);
        }
    }

    // Case: one packet reaches the same SetZImage address under two color
    // image widths. Z memory is linear RDRAM and each draw indexes it with
    // its own width, so an 8-wide near box over rows 0..4 sets the first 32
    // cells: rows 0 and 1 of the 16-wide image, where the far box is hidden.
    {
        const NARROW_ADDR: u32 = 0x3000;
        let z_mode = [0x2f00_0030, 0x0030 | (2 << 8)]; // GPU-supported Z_CMP | Z_UPD, full coverage
        let mut p = Vec::new();
        p.extend(set_scissor_words(W, H));
        p.extend(set_z_image_words(ZBUF_ADDR));
        p.extend(set_other_modes_fill());
        p.extend(set_color_image_words(ZBUF_ADDR, W));
        p.extend(set_fill_color_words(0xfffc_fffc));
        p.extend(fill_full_words(W, H));
        p.extend(set_color_image_words(CBUF_ADDR, W));
        p.extend(set_fill_color_words(
            (u32::from(BG_RGBA16) << 16) | u32::from(BG_RGBA16),
        ));
        p.extend(fill_full_words(W, H));
        p.extend(set_combine_primitive());
        p.extend(z_mode);
        let mut wide = p.clone();
        wide.extend(set_prim_color_words(BLUE_RGBA8));
        wide.extend(tri_z_box(0, W, 0, H, 0x6000 << 16, 0, 0, 0));
        let narrow_start = p.len();
        p.extend(set_color_image_words(NARROW_ADDR, W / 2));
        p.extend(set_prim_color_words(GREEN_RGBA8));
        p.extend(tri_z_box(0, W / 2, 0, 4, 0x2000 << 16, 0, 0, 0));
        let wide_start = p.len();
        p.extend(set_color_image_words(CBUF_ADDR, W));
        p.extend(set_prim_color_words(RED_RGBA8));
        p.extend(tri_z_box(0, W, 0, H, 0x5000 << 16, 0, 0, 0));
        let mut narrow = set_scissor_words(W, H).to_vec();
        narrow.extend(set_z_image_words(ZBUF_ADDR));
        narrow.extend(set_combine_primitive());
        narrow.extend(z_mode);
        narrow.extend_from_slice(&p[narrow_start..wide_start]);
        let mut back = set_scissor_words(W, H).to_vec();
        back.extend(set_z_image_words(ZBUF_ADDR));
        back.extend(set_combine_primitive());
        back.extend(z_mode);
        back.extend_from_slice(&p[wide_start..]);
        let split = [wide, narrow, back];
        let frames = run_sequence("z-image-at-two-widths", &[p]);
        let px = |x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([frames[0][off], frames[0][off + 1]])
        };
        assert_eq!(
            px(12, 1),
            BG_RGBA16,
            "row 1 holds the narrow box's Z: hidden"
        );
        assert_eq!(
            px(3, 2),
            0xf801,
            "row 2 is beyond the narrow box's cells: drawn"
        );
        let frames = run_sequence("wide-narrow-wide-z", &split);
        let pixel = |row: usize| {
            let offset = row * W as usize * 2;
            u16::from_be_bytes([frames[2][offset], frames[2][offset + 1]])
        };
        assert_eq!(pixel(1), 0x003f, "narrow depth hides the later red draw");
        assert_eq!(
            pixel(2),
            0xf801,
            "untouched narrow prefix retains far depth"
        );
        assert_eq!(pixel(7), 0xf801, "untouched wide tail retains far depth");

        #[cfg(feature = "host-gpu-tests")]
        {
            use crate::targets::rdp_raster::{session::GpuZHostSyncState, ZBufferKey};

            let (mut backend, mut session) = deferred_backend();
            publish_packet(&mut backend, &mut session, split[0].clone(), &[]).unwrap();
            let zk = ZBufferKey::try_new(
                fn64_render_ir::PhysicalAddress::try_new(ZBUF_ADDR).unwrap(),
                crate::targets::ColorTargetExtent::try_new(W, H).unwrap(),
            )
            .unwrap();
            assert!(matches!(
                backend.gpu_rdp_z_host_sync_state(zk),
                Some(GpuZHostSyncState::DirtyOnGpu(_))
            ));

            // Both members execute before either publishes. The final wide
            // draw must see the narrow update, not the committed GPU image.
            let mut rdram = vec![0; LAYOUT_BYTES as usize];
            publish_batch(&mut backend, &mut session, &split[1..], &mut rdram);
            let registry = backend.color_targets().unwrap();
            let color = registry
                .residents()
                .iter()
                .find(|r| r.key().address().get() == CBUF_ADDR)
                .unwrap();
            assert_eq!(color.device_bytes().device_bytes(), &frames[2]);
            let cells = registry.depth_surface(ZBUF_ADDR, zk.extent()).unwrap();
            assert!(cells[31].z < cells[32].z);
            assert_eq!(cells[32], cells[127]);
            backend
                .sync_gpu_resident_rdram_range(zk.range(), &mut rdram)
                .unwrap();
            let mut bytes = [0; TARGET_BYTES];
            fn64_runtime::RdramView::from_storage(&rdram)
                .copy_logical_bytes(fn64_runtime::RdramAddr::from_offset(ZBUF_ADDR), &mut bytes);
            assert!(bytes[62..64] < bytes[64..66]);
            assert_eq!(bytes[64..66], bytes[TARGET_BYTES - 2..]);

            // Reverse the run order too. A narrow final draw must survive
            // publication of the wider depth image staged by the first run.
            // The narrow draw declares a DepthFramebuffer seed (8-wide view
            // differs from the earlier 16-wide clear key) and a ColorFramebuffer
            // seed for the new narrow color target.
            let (mut backend, mut session) = deferred_backend();
            let packet = split[..2].concat();
            publish_packet(
                &mut backend,
                &mut session,
                packet,
                &[vec![0; TARGET_BYTES / 2], vec![0; TARGET_BYTES / 2]],
            )
            .unwrap();
            let registry = backend.color_targets().unwrap();
            let cells = registry.depth_surface(ZBUF_ADDR, zk.extent()).unwrap();
            assert!(cells[31].z < cells[32].z);
            assert_eq!(cells[32], cells[127]);
        }
    }
}

/// Cross-backend differential parity for `TextureRectangle` / `TextureRectangleFlip`
/// sampling `Texel1` and `Texel1Alpha` (`tile1 = (tile_index + 1) & 7`), driving
/// identical raw-DPC command streams through BOTH
/// `fn64_render_reference::ReferenceBackend` and `WgpuBackend` and asserting 100%
/// byte-for-byte RDRAM parity across:
/// - `OneCycle` `ColorInput::Texel1`, `ColorInput::Texel1Alpha`, and
///   `AlphaInput::Texel1` with distinct tiles (`tile 2 -> tile 3`), distinct TMEM
///   addresses, odd `ult` first-row XOR4 parity on `tile1`, distinct clamp/mirror/mask,
///   graduated `IA8` alpha blended over a background, and both `Point` and `Bilinear`
///   filtering;
/// - `tile 7 -> tile 0` wraparound (`(7 + 1) & 7 == 0`) with `CI4` + `G_TT_RGBA16`
///   TLUT and distinct per-tile 4-bit palette selectors (`palette = 0` vs `palette = 1`);
/// - `TwoCycle` `Texel1` + `Texel1Alpha` + `Combined` carry for both `G_TEXRECT`
///   (`0x24`) and `G_TEXRECTFLIP` (`0x25`);
/// - Negative control: when `tile1` is unbound, single-tile `Texel0` draws succeed on
///   both backends while `Texel1` / `Texel1Alpha` draws trap loudly on both backends.
#[test]
fn cross_backend_differential_texrect_texel1_and_texel1_alpha() {
    use fn64_render::RenderConfig;

    const W: u32 = 64;
    const H: u32 = 32;
    const CBUF_ADDR: u32 = TARGET_ADDRESS; // 0x2000..0x3000 (4096 bytes)
    const TARGET_BYTES: usize = (W * H * 2) as usize;
    const TEX0_ADDR: u32 = 0x0200;
    const TEX1_ADDR: u32 = 0x0400;
    const TLUT_ADDR: u32 = 0x0600;

    fn set_color_image_words(addr: u32, width: u32) -> [u32; 2] {
        [
            (0x3fu32 << 24) | (0 << 21) | (2 << 19) | (width - 1),
            addr,
        ]
    }
    fn set_fill_color_words(color: u32) -> [u32; 2] {
        [0x37u32 << 24, color]
    }
    fn fill_rect_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x36u32 << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
        ]
    }
    fn set_scissor_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x2du32 << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
        ]
    }
    fn set_env_color_words(rgba8: u32) -> [u32; 2] {
        [0x3bu32 << 24, rgba8]
    }
    fn set_prim_color_words(lod_frac: u8, rgba8: u32) -> [u32; 2] {
        [(0x3au32 << 24) | u32::from(lod_frac), rgba8]
    }
    fn pack_combine(rgb0: [u32; 4], alpha0: [u32; 4], rgb1: [u32; 4], alpha1: [u32; 4]) -> [u32; 2] {
        let w0 = (0x3cu32 << 24)
            | ((rgb0[0] & 0x0f) << 20)
            | ((rgb0[2] & 0x1f) << 15)
            | ((alpha0[0] & 0x07) << 12)
            | ((alpha0[2] & 0x07) << 9)
            | ((rgb1[0] & 0x0f) << 5)
            | (rgb1[2] & 0x1f);
        let w1 = ((rgb0[1] & 0x0f) << 28)
            | ((rgb1[1] & 0x0f) << 24)
            | ((alpha1[0] & 0x07) << 21)
            | ((alpha1[2] & 0x07) << 18)
            | ((rgb0[3] & 0x07) << 15)
            | ((alpha0[1] & 0x07) << 12)
            | ((alpha0[3] & 0x07) << 9)
            | ((rgb1[3] & 0x07) << 6)
            | ((alpha1[1] & 0x07) << 3)
            | (alpha1[3] & 0x07);
        [w0, w1]
    }
    fn set_other_modes_combined(cycle: u32, tlut: u32, filter: u32, low: u32) -> [u32; 2] {
        // G_TC_FILT (6 << 9), G_CD_DISABLE (3 << 6), G_AD_DISABLE (3 << 4)
        let high = (cycle << 20) | (tlut << 14) | (filter << 12) | (6 << 9) | (3 << 6) | (3 << 4);
        [(0x2fu32 << 24) | high, low]
    }
    fn set_texture_image_words(fmt: u32, siz: u32, width: u32, addr: u32) -> [u32; 2] {
        [
            (0x3du32 << 24) | ((fmt & 7) << 21) | ((siz & 3) << 19) | ((width - 1) & 0xfff),
            addr,
        ]
    }
    #[allow(clippy::too_many_arguments)]
    fn set_tile_words(
        fmt: u32,
        siz: u32,
        line: u32,
        tmem: u32,
        tile: u32,
        palette: u32,
        cm_t: u32,
        mask_t: u32,
        shift_t: u32,
        cm_s: u32,
        mask_s: u32,
        shift_s: u32,
    ) -> [u32; 2] {
        [
            (0x35u32 << 24)
                | ((fmt & 7) << 21)
                | ((siz & 3) << 19)
                | ((line & 0x1ff) << 9)
                | (tmem & 0x1ff),
            ((tile & 7) << 24)
                | ((palette & 0xf) << 20)
                | ((cm_t & 3) << 18)
                | ((mask_t & 0xf) << 14)
                | ((shift_t & 0xf) << 10)
                | ((cm_s & 3) << 8)
                | ((mask_s & 0xf) << 4)
                | (shift_s & 0xf),
        ]
    }
    fn set_tile_size_words(tile: u32, uls: u16, ult: u16, lrs: u16, lrt: u16) -> [u32; 2] {
        [
            (0x32u32 << 24) | (u32::from(uls & 0xfff) << 12) | u32::from(ult & 0xfff),
            ((tile & 7) << 24) | (u32::from(lrs & 0xfff) << 12) | u32::from(lrt & 0xfff),
        ]
    }
    fn load_sync_words() -> [u32; 2] {
        [0x26u32 << 24, 0]
    }
    fn load_tile_words(tile: u32, uls: u16, ult: u16, lrs: u16, lrt: u16) -> [u32; 2] {
        [
            (0x34u32 << 24) | (u32::from(uls & 0xfff) << 12) | u32::from(ult & 0xfff),
            ((tile & 7) << 24) | (u32::from(lrs & 0xfff) << 12) | u32::from(lrt & 0xfff),
        ]
    }
    fn load_tlut_words(tile: u32, entries: u32) -> [u32; 2] {
        [0x30u32 << 24, ((tile & 7) << 24) | (((entries - 1) & 0x3ff) << 14)]
    }
    #[allow(clippy::too_many_arguments)]
    fn texrect_cmd(
        flip: bool,
        tile: u32,
        ulx: u16,
        uly: u16,
        lrx: u16,
        lry: u16,
        uls: i16,
        ult: i16,
        dsdx: i16,
        dtdy: i16,
    ) -> [u32; 4] {
        let opcode = if flip { 0x25u32 } else { 0x24u32 };
        [
            (opcode << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            ((tile & 7) << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            (u32::from(uls as u16) << 16) | u32::from(ult as u16),
            (u32::from(dsdx as u16) << 16) | u32::from(dtdy as u16),
        ]
    }

    let run_both = |name: &str, words: &[u32], blobs: &[(u32, &[u8])]| -> Vec<u8> {
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for (i, &w) in words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        for &(addr, data) in blobs {
            for (i, &b) in data.iter().enumerate() {
                ref_rdram[(addr as usize + i) ^ 3] = b;
            }
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF_ADDR, true)
            .unwrap_or_else(|e| panic!("[{name}] reference failed: {e}"));
        let expected: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();

        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for &(addr, data) in blobs {
            let start = addr as usize;
            wgpu_rdram[start..start + data.len()].copy_from_slice(data);
        }
        let request = session.plan_request(capture(words.to_vec()));
        let planned = wgpu_backend
            .plan_raw_dpc(request)
            .unwrap_or_else(|e| panic!("[{name}] wgpu plan failed: {e}"));
        let read_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound = session.finalize_and_submit(planned, read_capture).unwrap();
        let submission = bound.submission();
        let prepared = wgpu_backend
            .execute_raw_dpc(bound)
            .unwrap_or_else(|e| panic!("[{name}] wgpu execute failed: {e}"));
        let staged = wgpu_backend.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("[{name}] expected RDRAM staged write");
                };
                range
            })
            .collect();
        let committed = session
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let copyback = wgpu_backend.committed_guest_render_target_bytes(submission);
        for (range, bytes) in staged_ranges.iter().zip(copyback.iter()) {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            wgpu_rdram[s..s + l].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = session.seal_publication(committed, ready).unwrap();
        let _ = wgpu_backend.publish_raw_dpc(capsule);

        let wgpu_resident = wgpu_backend
            .color_targets()
            .unwrap()
            .residents()
            .iter()
            .find(|r| r.key().address().get() == CBUF_ADDR)
            .unwrap()
            .device_bytes()
            .device_bytes();
        assert_eq!(
            wgpu_resident,
            &expected[..],
            "[{name}] WgpuBackend resident diverged from ReferenceBackend"
        );
        assert_eq!(
            &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES],
            &expected[..],
            "[{name}] WgpuBackend guest RDRAM copyback diverged from ReferenceBackend"
        );
        expected
    };

    // Case 1: OneCycle ColorInput::Texel1 + ColorInput::Texel1Alpha + AlphaInput::Texel1
    // across distinct tiles (tile 2 = RGBA16 wrapped/mirrored at TMEM 0, tile 3 = IA8 with
    // odd ult=4 first-row XOR4 parity and clamp at TMEM 64), tested in both Point and Bilinear
    // with FORCE_BL source-over alpha blending so 8-bit AlphaInput::Texel1 modulates RDRAM bytes.
    {
        let tex0_rgba16: [u16; 16] = [
            0xF801, 0x07C1, 0x003F, 0xFFC1, 0xF83F, 0x07FF, 0x8421, 0xFFFF,
            0x7801, 0x03E1, 0x001F, 0x7BE1, 0x781F, 0x03FF, 0x4211, 0xC631,
        ];
        let mut tex0_bytes = Vec::with_capacity(32);
        for px in tex0_rgba16 {
            tex0_bytes.extend_from_slice(&px.to_be_bytes());
        }
        // 8x4 IA8 image (8 bytes/row = 1 TMEM word/row); rows 1..=3 are loaded with ult=1 (4 in u10.2)
        // so tile 3 exercises odd first-row XOR4 parity independently of tile 2's even origin!
        let mut tex1_ia8 = Vec::with_capacity(32);
        for row in 0..4u8 {
            for col in 0..8u8 {
                let intensity = (row * 4 + (col & 3)).min(15);
                let alpha = ((col * 3 + row * 5) & 0x0f).max(1);
                tex1_ia8.push((intensity << 4) | alpha);
            }
        }

        for (filter_name, filter_bits, dsdx, dtdy) in [
            ("point", 0u32, 1024i16, 1024i16),
            ("bilinear", 2u32, 640i16, 640i16),
        ] {
            let mut words = Vec::new();
            words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
            // Clear CBUF to a distinct non-black slate color so source-over alpha blending is observable.
            // Use 5-bit channels <= 3 (`0x18C7` = RGB5 `(3, 3, 3)`) so `WgpuBackend`'s hardware
            // zero-extended RGBA16 memory read (`c5 << 3`, paraLLEl-RDP `memory_interfacing.h:382`)
            // and `ReferenceBackend`'s `(c5 << 3) | (c5 >> 2)` working surface decode the exact same
            // `[24, 24, 24]` background while this test pins `Texel1`/`Texel1Alpha` parity.
            words.extend([0x2f30_0000, 0]);
            words.extend(set_color_image_words(CBUF_ADDR, W));
            words.extend(set_fill_color_words(0x18C7_18C7));
            words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));

            // Load tile 2: 4x4 RGBA16 at TMEM word 0, mirror+wrap (cm=1, mask=2).
            words.extend(set_texture_image_words(0, 2, 4, TEX0_ADDR));
            words.extend(set_tile_words(0, 2, 1, 0, 2, 0, 1, 2, 0, 1, 2, 0));
            words.extend(load_sync_words());
            words.extend(load_tile_words(2, 0, 0, 3 * 4, 3 * 4));

            // Load tile 3: IA8 (fmt=3, siz=1), width=8, loaded at TMEM word 64 with odd ult=1*4=4..3*4=12,
            // clamped on both axes (cm=2, mask=0).
            words.extend(set_texture_image_words(3, 1, 8, TEX1_ADDR));
            words.extend(set_tile_words(3, 1, 1, 64, 3, 0, 2, 0, 0, 2, 0, 0));
            words.extend(load_sync_words());
            words.extend(load_tile_words(3, 0, 4, 7 * 4, 3 * 4));

            // OneCycle SetCombine:
            //   RGB   = (TEXEL1[2] - TEXEL0[1]) * TEXEL1_ALPHA[9] + TEXEL0[1]
            //   Alpha = (ZERO[7]   - ZERO[7])   * ZERO[7]         + TEXEL1[2]
            let rgb = [2, 1, 9, 1];
            let alpha = [7, 7, 7, 2];
            words.extend(pack_combine(rgb, alpha, rgb, alpha));
            // Source-over FORCE_BL + IM_RD: 0x0050_4240
            // 48x32 = 1,536 pixels (>= MIN_PARALLEL_TEXRECT_PIXELS and >= 8 rows) on "point"
            // exercises band_pool parallel rasterization with prepared_sampler1;
            // 12x10 = 120 pixels on "bilinear" exercises single-threaded filtered sampling.
            let (lrx_px, lry_px) = if filter_bits == 0 {
                (49u16, 32u16)
            } else {
                (13u16, 11u16)
            };
            words.extend(set_other_modes_combined(0, 0, filter_bits, 0x0050_4240));
            words.extend(texrect_cmd(
                false,
                2,
                1 * 4,
                0,
                lrx_px * 4,
                lry_px * 4,
                0,
                4 * 8, // t starts at 1.0 texel (tile 3's odd origin ult=1)
                dsdx,
                dtdy,
            ));

            let out = run_both(
                &format!("one-cycle-texel1-and-texel1alpha-{filter_name}"),
                &words,
                &[(TEX0_ADDR, &tex0_bytes), (TEX1_ADDR, &tex1_ia8)],
            );
            // Verify non-trivial draw: drawn region differs from clear color 0x18C7.
            assert!(
                out.chunks_exact(2).any(|px| px != 0x18C7u16.to_be_bytes()),
                "[{filter_name}] texrect must modify pixels from background"
            );
        }
    }

    // Case 2: Wraparound `tile 7 -> tile 0` (`(7 + 1) & 7 == 0`) under CI4 + G_TT_RGBA16 TLUT,
    // with distinct palette banks (`palette = 0` on tile 7 vs `palette = 1` on tile 0),
    // PLUS TwoCycle `(TEXEL1 - TEXEL0) * ENV_ALPHA + TEXEL0` -> `(COMBINED - 0) * PRIM + 0`
    // for both G_TEXRECT (0x24) and G_TEXRECTFLIP (0x25).
    {
        // 32 TLUT entries (palettes 0 and 1, 16 entries each) with distinct vivid colors.
        let mut tlut_bytes = Vec::with_capacity(64);
        for i in 0..32u16 {
            let entry = if i < 16 {
                ((i * 2) << 11) | ((15 - i) << 6) | 1 // Palette 0: red-green ramp
            } else {
                let j = i - 16;
                (j << 6) | ((j * 2) << 1) | (j & 1) // Palette 1: green-blue ramp with alternating alpha
            };
            tlut_bytes.extend_from_slice(&entry.to_be_bytes());
        }
        // Two distinct 16x4 CI4 textures (8 bytes = 1 TMEM word per row, 32 bytes total each).
        let mut ci4_tile7 = Vec::with_capacity(32);
        let mut ci4_tile0 = Vec::with_capacity(32);
        for row in 0..4u8 {
            for byte_col in 0..8u8 {
                let hi7 = (row * 3 + byte_col * 2) & 0x0f;
                let lo7 = (row * 3 + byte_col * 2 + 1) & 0x0f;
                ci4_tile7.push((hi7 << 4) | lo7);

                let hi0 = (15 - ((row * 5 + byte_col) & 0x0f)) & 0x0f;
                let lo0 = (15 - ((row * 5 + byte_col + 3) & 0x0f)) & 0x0f;
                ci4_tile0.push((hi0 << 4) | lo0);
            }
        }

        for flip in [false, true] {
            let mut words = Vec::new();
            words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
            words.extend([0x2f30_0000, 0]);
            words.extend(set_color_image_words(CBUF_ADDR, W));
            words.extend(set_fill_color_words(0x0001_0001));
            words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));

            // Load 32-entry RGBA16 TLUT into high TMEM word 256 via tile 6 (canonical 4-bit SetTile).
            words.extend(set_texture_image_words(0, 2, 1, TLUT_ADDR));
            words.extend(set_tile_words(0, 0, 0, 256, 6, 0, 0, 0, 0, 0, 0, 0));
            words.extend(load_sync_words());
            words.extend(load_tlut_words(6, 32));

            // Load CI4 bytes for tile 7 into TMEM word 0 via 16-bit load tile 5 (width=4 16b texels = 8 bytes/row, 4 rows).
            words.extend(set_texture_image_words(0, 2, 4, TEX0_ADDR));
            words.extend(set_tile_words(0, 2, 1, 0, 5, 0, 0, 0, 0, 0, 0, 0));
            words.extend(load_sync_words());
            words.extend(load_tile_words(5, 0, 0, 3 * 4, 3 * 4));
            // Configure render tile 7: CI4 (fmt=2, siz=0), line=1, tmem=0, palette=0, mask_s=4, mask_t=2.
            words.extend(set_tile_words(2, 0, 1, 0, 7, 0, 0, 2, 0, 0, 4, 0));
            words.extend(set_tile_size_words(7, 0, 0, 15 * 4, 3 * 4));

            // Load CI4 bytes for tile 0 into TMEM word 16 via 16-bit load tile 5.
            words.extend(set_texture_image_words(0, 2, 4, TEX1_ADDR));
            words.extend(set_tile_words(0, 2, 1, 16, 5, 0, 0, 0, 0, 0, 0, 0));
            words.extend(load_sync_words());
            words.extend(load_tile_words(5, 0, 0, 3 * 4, 3 * 4));
            // Configure render tile 0: CI4 (fmt=2, siz=0), line=1, tmem=16, palette=1, mask_s=4, mask_t=2.
            words.extend(set_tile_words(2, 0, 1, 16, 0, 1, 0, 2, 0, 0, 4, 0));
            words.extend(set_tile_size_words(0, 0, 0, 15 * 4, 3 * 4));

            words.extend(set_env_color_words(0x0000_0099)); // env alpha = 0x99
            words.extend(set_prim_color_words(0x66, 0xE0C0_FF80));
            // TwoCycle:
            //   Cycle 0: RGB = (TEXEL1[2] - TEXEL0[1]) * TEXEL1_ALPHA[9] + TEXEL0[1]
            //            A   = (TEXEL1[2] - TEXEL0[1]) * PRIM_LOD_FRAC[6] + TEXEL0[1]
            //   Cycle 1: RGB = (COMBINED[0] - ZERO[15]) * PRIMITIVE[3] + ZERO[7]
            //            A   = (ZERO[7] - ZERO[7]) * ZERO[7] + COMBINED[0]
            // Notice TLUT palette 1 entries carry distinct 1-bit alphas across alternating
            // CI4 indices so ColorInput::Texel1Alpha (C = 9) observably switches between
            // tile 0 and tile 7 across pixels!
            words.extend(pack_combine(
                [2, 1, 9, 1],
                [2, 1, 6, 1],
                [0, 15, 3, 7],
                [7, 7, 7, 0],
            ));
            // TwoCycle (1), G_TT_RGBA16 (2), Bilinear (2), opaque render mode 0x0f0a_4000
            words.extend(set_other_modes_combined(1, 2, 2, 0x0f0a_4000));
            words.extend(texrect_cmd(
                flip,
                7, // wraps to tile1 = (7 + 1) & 7 = 0!
                2 * 4,
                2 * 4,
                14 * 4,
                12 * 4,
                0,
                0,
                768,
                512,
            ));

            let blobs = [
                (TLUT_ADDR, tlut_bytes.as_slice()),
                (TEX0_ADDR, ci4_tile7.as_slice()),
                (TEX1_ADDR, ci4_tile0.as_slice()),
            ];
            let out = run_both("two-cycle-tile7-to-tile0", &words, &blobs);
            assert!(out.chunks_exact(2).any(|px| px != 0x0001u16.to_be_bytes()));

            let mode = words.len() - 6;
            let high = words[mode] | (1 << 16);
            words[mode] = high;
            let clamp = run_both("lod-clamp", &words, &blobs);
            assert_ne!(clamp, out);
            words[mode] = high | (1 << 17);
            assert_eq!(run_both("lod-sharpen", &words, &blobs), clamp);
            words[mode] = high | (2 << 17);
            assert_eq!(run_both("lod-detail-magnify", &words, &blobs), out);

            // At unit step, detail moves both inputs to tile 0. Compare
            // directly with a clamped draw whose primitive tile is 0.
            *words.last_mut().unwrap() = (768 << 16) | 1024;
            let detail = run_both("lod-detail-unit", &words, &blobs);
            words[mode] = high;
            let tile_word = words.len() - 3;
            words[tile_word] &= !(7 << 24);
            assert_eq!(run_both("lod-wrapped-base", &words, &blobs), detail);
        }
    }

    // Detail LOD across a full S5.10 remainder period. Solid clamped
    // tiles make every color change a tile change, including tile 7 -> 0.
    let red = 0xf801_u16.to_be_bytes().repeat(4);
    let green = 0x07c1_u16.to_be_bytes().repeat(4);
    for (flip, ds, dt, period, successor) in [
        (false, 1023, 0, 32, 31),
        (false, 1000, 0, 4, 1),
        (true, 1000, 0, 4, 1),
        (false, 0, 1008, 2, 1),
        (false, -1025, 0, 32, 1),
        (true, 0, -1040, 2, 1),
    ] {
        let mut words = Vec::new();
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x0001_0001));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        for (tile, word, addr) in [(7, 0, TEX0_ADDR), (0, 1, TEX1_ADDR)] {
            words.extend(set_texture_image_words(0, 2, 4, addr));
            words.extend(set_tile_words(0, 2, 1, word, tile, 0, 2, 0, 0, 2, 0, 0));
            words.extend(load_sync_words());
            words.extend(load_tile_words(tile, 0, 0, 3 * 4, 0));
        }
        let rgb = [15, 15, 16, 1];
        let alpha = [7, 7, 7, 1];
        words.extend(pack_combine(rgb, alpha, rgb, alpha));
        let [hi, lo] = set_other_modes_combined(0, 0, 0, 0x0f0a_4000);
        words.extend([hi | (1 << 16) | (2 << 17), lo]);
        words.extend(texrect_cmd(flip, 7, 0, 0, 32 * 4, 32 * 4, 0, 0, ds, dt));
        let out = run_both(
            "fractional-detail-lod",
            &words,
            &[(TEX0_ADDR, &red), (TEX1_ADDR, &green)],
        );
        for y in 0..32 {
            for x in 0..32 {
                let step = if flip ^ (dt != 0) { y } else { x };
                let use_next = if ds < 0 || dt < 0 {
                    step % period < successor
                } else {
                    step % period >= period - successor
                };
                let expected = if use_next { &green } else { &red };
                let offset = (y * W as usize + x) * 2;
                assert_eq!(
                    &out[offset..offset + 2], &expected[..2],
                    "({x},{y}) ds={ds} dt={dt} flip={flip}",
                );
            }
        }
    }

    // Case 3: Negative & positive control when tile1 = (tile + 1) & 7 is UNBOUND:
    // - A single-tile Texel0-only draw on tile 4 (with tile 5 unbound) MUST succeed on both backends.
    // - A Texel1 draw on tile 4 (with tile 5 unbound) MUST fail loudly on both backends.
    {
        let tex0_bytes: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
        let build_packet = |use_texel1: bool| -> Vec<u32> {
            let mut words = Vec::new();
            words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
            words.extend([0x2f30_0000, 0]);
            words.extend(set_color_image_words(CBUF_ADDR, W));
            words.extend(set_fill_color_words(0x0001_0001));
            words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
            // Only tile 4 is bound; tile 5 is left unbound (and in ReferenceBackend its default 0..0 clamp is valid
            // ONLY if we instead make tile 5 unbindable with reversed clamp uls=4 > lrs=0, OR wait:
            // in ReferenceBackend fresh Tile default has uls=0,lrs=0 -> 1x1 texture if TMEM is initialized!
            // Setting SetTile(clamp_s=true) + SetTileSize(uls=8, lrs=0) on tile 5 makes tile 5 unbound/unusable
            // in ReferenceBackend (`texture_for_tile` returns `None`) AND omitting SetTileSize on tile 5 in a
            // separate Wgpu-unbound check tests missing SetTile/SetTileSize!).
            words.extend(set_texture_image_words(0, 2, 4, TEX0_ADDR));
            words.extend(set_tile_words(0, 2, 1, 0, 4, 0, 0, 0, 0, 2, 0, 0));
            words.extend(load_sync_words());
            words.extend(load_tile_words(4, 0, 0, 3 * 4, 0));

            let src = if use_texel1 { 2 } else { 1 };
            let rgb = [15, 15, 16, src];
            let alpha = [7, 7, 7, src];
            words.extend(pack_combine(rgb, alpha, rgb, alpha));
            words.extend(set_other_modes_combined(0, 0, 0, 0x0f0a_4000));
            words.extend(texrect_cmd(false, 4, 0, 0, 4 * 4, 1 * 4, 0, 0, 1024, 1024));
            words
        };

        // Positive control: Texel0-only draw with tile 5 never touched succeeds and matches byte-for-byte.
        let ok_words = build_packet(false);
        let base = run_both(
            "single-tile-texel0-ignores-unbound-tile1",
            &ok_words,
            &[(TEX0_ADDR, &tex0_bytes)],
        );

        // Control A: TEXEL1 over tile 5 with no SetTile/SetTileSize reads the
        // power-on tile on WgpuBackend rather than refusing.
        let bad_words = build_packet(true);
        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        wgpu_rdram[TEX0_ADDR as usize..TEX0_ADDR as usize + tex0_bytes.len()]
            .copy_from_slice(&tex0_bytes);
        let planned = wgpu_backend
            .plan_raw_dpc(session.plan_request(capture(bad_words)))
            .unwrap();
        let read_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound = session.finalize_and_submit(planned, read_capture).unwrap();
        wgpu_backend
            .execute_raw_dpc(bound)
            .expect("TEXEL1 over an undefined tile1 reads power-on state");

        // The reference cannot decode the reversed tile+1 as an image.
        // Both ignore it for TEXEL0. Only wgpu can address it for TEXEL1.
        let mut with_reversed_tile5_texel0 = Vec::new();
        with_reversed_tile5_texel0.extend(set_tile_words(0, 2, 1, 0, 5, 0, 2, 0, 0, 2, 0, 0));
        with_reversed_tile5_texel0.extend(set_tile_size_words(5, 8, 0, 0, 0));
        with_reversed_tile5_texel0.extend(build_packet(false));
        let _ = run_both(
            "texel0-only-ignores-reversed-clamp-tile1",
            &with_reversed_tile5_texel0,
            &[(TEX0_ADDR, &tex0_bytes)],
        );

        let mut with_reversed_tile5_texel1 = Vec::new();
        with_reversed_tile5_texel1.extend(set_tile_words(0, 2, 1, 0, 5, 0, 2, 0, 0, 2, 0, 0));
        with_reversed_tile5_texel1.extend(set_tile_size_words(5, 8, 0, 0, 0));
        with_reversed_tile5_texel1.extend(build_packet(true));

        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for (i, &w) in with_reversed_tile5_texel1.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        for (i, &b) in tex0_bytes.iter().enumerate() {
            ref_rdram[(TEX0_ADDR as usize + i) ^ 3] = b;
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (with_reversed_tile5_texel1.len() * 4) as u32;
        let ref_err = ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF_ADDR, true)
            .expect_err("ReferenceBackend must reject TEXEL1 when tile+1 has no valid tile image");
        assert!(
            ref_err.to_string().contains("TEXEL1") || ref_err.to_string().contains("tile"),
            "unexpected ReferenceBackend error for reversed-clamp tile1: {ref_err}"
        );

        let (mut wgpu_backend2, mut session2) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend2, W, H);
        let planned2 = wgpu_backend2
            .plan_raw_dpc(session2.plan_request(capture(with_reversed_tile5_texel1)))
            .unwrap();
        let read_capture2 = DeferredGuestReadCapture::new(
            planned2
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound2 = session2
            .finalize_and_submit(planned2, read_capture2)
            .unwrap();
        wgpu_backend2
            .execute_raw_dpc(bound2)
            .expect("TEXEL1 uses the ten-bit clamp endpoint of tile+1");

        // Clamp LOD has no mip levels on a rectangle, so even a TEXEL1-only
        // program reads the primitive tile. Tile 5 has no descriptor here.
        let mut lod_words = build_packet(true);
        let mode = lod_words.len() - 6;
        lod_words[mode] |= 1 << 16;
        let lod = run_both("lod-texel1-only", &lod_words, &[(TEX0_ADDR, &tex0_bytes)]);
        assert_eq!(lod, base);

        // PRIM_LOD_FRAC is an independent multiplier even when both
        // samplers select the base. Exercise it in RGB so coverage cannot
        // hide a change to the result.
        let rgb = [2, 15, 14, 7];
        let alpha = [7, 7, 7, 2];
        lod_words[mode - 2..mode].copy_from_slice(&pack_combine(rgb, alpha, rgb, alpha));
        let modulated = |frac| {
            let mut words = set_prim_color_words(frac, 0).to_vec();
            words.extend_from_slice(&lod_words);
            run_both("lod-prim-fraction", &words, &[(TEX0_ADDR, &tex0_bytes)])
        };
        assert_ne!(modulated(0), modulated(128));

        // Control D: TwoCycle cycle-1 swapped TEXEL0 (even when A == B) over an undefined
        // tile1 reads the power-on tile rather than refusing.
        {
            let mut missing_swapped = Vec::new();
            missing_swapped.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
            missing_swapped.extend([0x2f30_0000, 0]);
            missing_swapped.extend(set_color_image_words(CBUF_ADDR, W));
            missing_swapped.extend(set_fill_color_words(0x0001_0001));
            missing_swapped.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
            missing_swapped.extend(set_texture_image_words(0, 2, 4, TEX0_ADDR));
            missing_swapped.extend(set_tile_words(0, 2, 1, 0, 4, 0, 2, 0, 0, 2, 0, 0));
            missing_swapped.extend(load_sync_words());
            missing_swapped.extend(load_tile_words(4, 0, 0, 3 * 4, 0));
            // Cycle 1 puts wire TEXEL0 (swapped -> tile1) in both A and B slots; tile 5 is unbound.
            missing_swapped.extend(pack_combine([15, 15, 16, 1], [7, 7, 7, 1], [1, 1, 16, 0], [7, 7, 7, 0]));
            missing_swapped.extend(set_other_modes_combined(1, 0, 0, 0x0f0a_4000));
            missing_swapped.extend(texrect_cmd(false, 4, 0, 0, 4 * 4, 1 * 4, 0, 0, 1024, 1024));

            let (mut wb, mut sess) = WgpuBackend::try_new().unwrap();
            configure_extent(&mut wb, W, H);
            let pl = wb
                .plan_raw_dpc(sess.plan_request(capture(missing_swapped)))
                .unwrap();
            let cap = DeferredGuestReadCapture::new(
                pl.guest_read_plan()
                    .reads()
                    .iter()
                    .map(|read| {
                        let s = read.range().start().get() as usize;
                        let l = read.range().len() as usize;
                        CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                    })
                    .collect(),
            );
            let bd = sess.finalize_and_submit(pl, cap).unwrap();
            wb.execute_raw_dpc(bd)
                .expect("TwoCycle cycle-1 wire TEXEL0 over an undefined tile1 reads power-on state");
        }

        // Case 4: TwoCycle Cycle-1 RT64/hardware TEXEL0->tex_val1 swap (`gbi.h` cycle-2 tile+1 convention):
        // Cycle 0 = `(0 - 0) * 0 + TEXEL0` (tile 2 = pure red 0xF801),
        // Cycle 1 = `(0 - 0) * 0 + TEXEL0` (swapped -> reads tile 3 = pure green 0x07C1, NOT [0,0,0,0]!).
        let red_tex = [0xF8u8, 0x01, 0xF8, 0x01, 0xF8, 0x01, 0xF8, 0x01];
        let green_tex = [0x07u8, 0xC1, 0x07, 0xC1, 0x07, 0xC1, 0x07, 0xC1];
        let mut swapped_words = Vec::new();
        swapped_words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        swapped_words.extend([0x2f30_0000, 0]);
        swapped_words.extend(set_color_image_words(CBUF_ADDR, W));
        swapped_words.extend(set_fill_color_words(0x0001_0001));
        swapped_words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        swapped_words.extend(set_texture_image_words(0, 2, 4, TEX0_ADDR));
        swapped_words.extend(set_tile_words(0, 2, 1, 0, 2, 0, 2, 0, 0, 2, 0, 0));
        swapped_words.extend(load_sync_words());
        swapped_words.extend(load_tile_words(2, 0, 0, 3 * 4, 0));
        swapped_words.extend(set_texture_image_words(0, 2, 4, TEX1_ADDR));
        swapped_words.extend(set_tile_words(0, 2, 1, 16, 3, 0, 2, 0, 0, 2, 0, 0));
        swapped_words.extend(load_sync_words());
        swapped_words.extend(load_tile_words(3, 0, 0, 3 * 4, 0));
        swapped_words.extend(pack_combine([15, 15, 16, 1], [7, 7, 7, 1], [15, 15, 16, 1], [7, 7, 7, 1]));
        swapped_words.extend(set_other_modes_combined(1, 0, 0, 0x0f0a_4000));
        swapped_words.extend(texrect_cmd(false, 2, 0, 0, 4 * 4, 2 * 4, 0, 0, 1024, 1024));

        let (mut wgpu_swapped, mut session_swapped) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_swapped, W, H);
        let mut swapped_rdram = vec![0u8; LAYOUT_BYTES as usize];
        swapped_rdram[TEX0_ADDR as usize..TEX0_ADDR as usize + 8].copy_from_slice(&red_tex);
        swapped_rdram[TEX1_ADDR as usize..TEX1_ADDR as usize + 8].copy_from_slice(&green_tex);
        let planned_swapped = wgpu_swapped
            .plan_raw_dpc(session_swapped.plan_request(capture(swapped_words)))
            .unwrap();
        let capture_swapped = DeferredGuestReadCapture::new(
            planned_swapped
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, swapped_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound_swapped = session_swapped
            .finalize_and_submit(planned_swapped, capture_swapped)
            .unwrap();
        let sub_swapped = bound_swapped.submission();
        let prep_swapped = wgpu_swapped.execute_raw_dpc(bound_swapped).unwrap();
        let staged_swapped = wgpu_swapped.staged_guest_render_target_writes(sub_swapped);
        let _ = session_swapped
            .commit_guest_render_target_writes(prep_swapped, staged_swapped)
            .unwrap();
        let copyback_swapped = wgpu_swapped.committed_guest_render_target_bytes(sub_swapped);
        // Copyback entry 0 is full clear, entry 1 is row 0 of the 4x2 texrect -> must be green 0x07C1!
        assert_eq!(
            &copyback_swapped[1][0..2],
            &0x07C1u16.to_be_bytes(),
            "TwoCycle cycle-1 wire TEXEL0 must sample tile1 (0x07C1 green) under RT64/hardware swap"
        );
    }
}

/// Cross-backend differential parity for S10.5 `±1024.0` modular texture-coordinate
/// wrapping in `TextureRectangle` and `TextureRectangleFlip`, driving identical
/// raw-DPC command streams through BOTH `fn64_render_reference::ReferenceBackend`
/// and `WgpuBackend` and asserting 100% byte-for-byte RDRAM parity across:
/// - half-open `0.0 -> 1024.0` endpoints (`lrs / lrt = 32768 = i16::MAX + 1`) on both
///   S and T axes (with `shift_s = 4, shift_t = 4, mirror = true` so every pixel's
///   shifted high bits participate);
/// - stepping past `+1024.0` (`+512.0 -> +1664.0`) on a clamped tile, where modular
///   `i16` wrap flips `+1024.0` to `-1024.0` and visibly switches the clamped texel
///   from the high edge (`3`) to the low edge (`0`) at the exact wrap column/row;
/// - negative `dsdx` / `dtdy` stepping below `-1024.0` (`-512.0 -> -1664.0`), including
///   a negative sub-1/32-texel fractional gradient (`dtdy = -165`) verifying Euclidean
///   floor stepping (`div_euclid`) + modular `i16` wrap;
/// - `OneCycle`, `TwoCycle` (`Bilinear`), `Copy` cycle (`dsdx = 4 << 10`), and
///   `G_TEXRECTFLIP` (`0x25`).
#[test]
fn cross_backend_differential_texrect_s10_5_modular_wrap() {
    use fn64_render::RenderConfig;

    const W: u32 = 64;
    const H: u32 = 64;
    const CBUF_ADDR: u32 = TARGET_ADDRESS; // 0x2000 (64*64*2 = 8192 = 0x2000 bytes -> 0x2000..0x4000)
    const TARGET_BYTES: usize = (W * H * 2) as usize;
    const TEX_ADDR: u32 = 0x0200;

    fn set_color_image_words(addr: u32, width: u32) -> [u32; 2] {
        [
            (0x3fu32 << 24) | (0 << 21) | (2 << 19) | (width - 1),
            addr,
        ]
    }
    fn set_fill_color_words(color: u32) -> [u32; 2] {
        [0x37u32 << 24, color]
    }
    fn fill_rect_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x36u32 << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
        ]
    }
    fn set_scissor_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x2du32 << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
        ]
    }
    fn pack_combine(rgb0: [u32; 4], alpha0: [u32; 4], rgb1: [u32; 4], alpha1: [u32; 4]) -> [u32; 2] {
        let w0 = (0x3cu32 << 24)
            | ((rgb0[0] & 0x0f) << 20)
            | ((rgb0[2] & 0x1f) << 15)
            | ((alpha0[0] & 0x07) << 12)
            | ((alpha0[2] & 0x07) << 9)
            | ((rgb1[0] & 0x0f) << 5)
            | (rgb1[2] & 0x1f);
        let w1 = ((rgb0[1] & 0x0f) << 28)
            | ((rgb1[1] & 0x0f) << 24)
            | ((alpha1[0] & 0x07) << 21)
            | ((alpha1[2] & 0x07) << 18)
            | ((rgb0[3] & 0x07) << 15)
            | ((alpha0[1] & 0x07) << 12)
            | ((alpha0[3] & 0x07) << 9)
            | ((rgb1[3] & 0x07) << 6)
            | ((alpha1[1] & 0x07) << 3)
            | (alpha1[3] & 0x07);
        [w0, w1]
    }
    fn set_other_modes_mode(cycle: u32, filter: u32, low: u32) -> [u32; 2] {
        let high = (cycle << 20) | (filter << 12) | (6 << 9) | (3 << 6) | (3 << 4);
        [(0x2fu32 << 24) | high, low]
    }
    fn set_texture_image_words(fmt: u32, siz: u32, width: u32, addr: u32) -> [u32; 2] {
        [
            (0x3du32 << 24) | ((fmt & 7) << 21) | ((siz & 3) << 19) | ((width - 1) & 0xfff),
            addr,
        ]
    }
    #[allow(clippy::too_many_arguments)]
    fn set_tile_words(
        fmt: u32,
        siz: u32,
        line: u32,
        tmem: u32,
        tile: u32,
        cm_t: u32,
        mask_t: u32,
        shift_t: u32,
        cm_s: u32,
        mask_s: u32,
        shift_s: u32,
    ) -> [u32; 2] {
        [
            (0x35u32 << 24)
                | ((fmt & 7) << 21)
                | ((siz & 3) << 19)
                | ((line & 0x1ff) << 9)
                | (tmem & 0x1ff),
            ((tile & 7) << 24)
                | ((cm_t & 3) << 18)
                | ((mask_t & 0xf) << 14)
                | ((shift_t & 0xf) << 10)
                | ((cm_s & 3) << 8)
                | ((mask_s & 0xf) << 4)
                | (shift_s & 0xf),
        ]
    }
    fn set_tile_size_words(tile: u32, uls: u16, ult: u16, lrs: u16, lrt: u16) -> [u32; 2] {
        [
            (0x32u32 << 24) | (u32::from(uls & 0xfff) << 12) | u32::from(ult & 0xfff),
            ((tile & 7) << 24) | (u32::from(lrs & 0xfff) << 12) | u32::from(lrt & 0xfff),
        ]
    }
    #[allow(clippy::too_many_arguments)]
    fn texrect_cmd(
        flip: bool,
        tile: u32,
        ulx: u16,
        uly: u16,
        lrx: u16,
        lry: u16,
        uls: i16,
        ult: i16,
        dsdx: i16,
        dtdy: i16,
    ) -> [u32; 4] {
        let opcode = if flip { 0x25u32 } else { 0x24u32 };
        [
            (opcode << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            ((tile & 7) << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            (u32::from(uls as u16) << 16) | u32::from(ult as u16),
            (u32::from(dsdx as u16) << 16) | u32::from(dtdy as u16),
        ]
    }

    // 4x4 RGBA16 texture with 16 mutually distinct opaque RGBA5551 colors.
    let texels: [u16; 16] = [
        0xF801, 0x07C1, 0x003F, 0xFFC1,
        0xF83F, 0x07FF, 0x8421, 0xFFFF,
        0x7801, 0x03E1, 0x001F, 0x7BE1,
        0x781F, 0x03FF, 0x4211, 0xC631,
    ];
    let mut tex_bytes = Vec::with_capacity(32);
    for px in texels {
        tex_bytes.extend_from_slice(&px.to_be_bytes());
    }

    let run_both = |name: &str, words: &[u32]| -> Vec<u8> {
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for (i, &w) in words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        for (i, &b) in tex_bytes.iter().enumerate() {
            ref_rdram[(TEX_ADDR as usize + i) ^ 3] = b;
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF_ADDR, true)
            .unwrap_or_else(|e| panic!("[{name}] reference failed: {e}"));
        let expected: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();

        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        wgpu_rdram[TEX_ADDR as usize..TEX_ADDR as usize + tex_bytes.len()]
            .copy_from_slice(&tex_bytes);
        let planned = wgpu_backend
            .plan_raw_dpc(session.plan_request(capture(words.to_vec())))
            .unwrap_or_else(|e| panic!("[{name}] wgpu plan failed: {e}"));
        let read_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound = session.finalize_and_submit(planned, read_capture).unwrap();
        let submission = bound.submission();
        let prepared = wgpu_backend
            .execute_raw_dpc(bound)
            .unwrap_or_else(|e| panic!("[{name}] wgpu execute failed: {e}"));
        let staged = wgpu_backend.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("[{name}] expected RDRAM staged write");
                };
                range
            })
            .collect();
        let committed = session
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let copyback = wgpu_backend.committed_guest_render_target_bytes(submission);
        for (range, bytes) in staged_ranges.iter().zip(copyback.iter()) {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            wgpu_rdram[s..s + l].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = session.seal_publication(committed, ready).unwrap();
        let _ = wgpu_backend.publish_raw_dpc(capsule);

        let wgpu_resident = wgpu_backend
            .color_targets()
            .unwrap()
            .residents()
            .iter()
            .find(|r| r.key().address().get() == CBUF_ADDR)
            .unwrap()
            .device_bytes()
            .device_bytes();
        assert_eq!(
            wgpu_resident,
            &expected[..],
            "[{name}] WgpuBackend resident diverged from ReferenceBackend"
        );
        assert_eq!(
            &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES],
            &expected[..],
            "[{name}] WgpuBackend guest RDRAM copyback diverged from ReferenceBackend"
        );
        expected
    };

    let passthrough_1cycle = pack_combine([15, 15, 16, 1], [7, 7, 7, 1], [15, 15, 16, 1], [7, 7, 7, 1]);
    let passthrough_2cycle = pack_combine([15, 15, 16, 1], [7, 7, 7, 1], [15, 15, 16, 0], [7, 7, 7, 0]);

    // Case 1: Exact half-open `0.0 -> 1024.0` on BOTH S and T (`64 px * 16.0 texels/px = 1024.0`,
    // `lrs = lrt = 32768 = i16::MAX + 1`), with `shift_s = 4, shift_t = 4` and `mirror = true, mask = 2`.
    {
        let mut words = Vec::new();
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x0001_0001));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));

        words.extend(set_texture_image_words(0, 2, 4, TEX_ADDR));
        words.extend(set_tile_words(0, 2, 1, 0, 0, 1, 2, 4, 1, 2, 4));
        words.extend([0x26u32 << 24, 0]);
        words.extend([0x34u32 << 24, (3 * 4) << 12 | (3 * 4)]);

        words.extend(passthrough_1cycle);
        words.extend(set_other_modes_mode(0, 0, 0x0f0a_4000));
        // 64x64 draw: uls=0, ult=0, dsdx=16<<10=16384, dtdy=16<<10=16384 -> lrs=32768, lrt=32768 (1024.0!)
        words.extend(texrect_cmd(
            false,
            0,
            0,
            0,
            (W * 4) as u16,
            (H * 4) as u16,
            0,
            0,
            16 << 10,
            16 << 10,
        ));
        let _ = run_both("half-open-0-to-1024-shifted-mirrored", &words);
    }

    // Case 2: Stepping PAST `+1024.0` (`+512.0 -> +1664.0`) on a clamped tile (`clamp_s = true, clamp_t = true`)!
    // Before `+1024.0` (`x <= 21`, `S <= +1016.0`), positive S10.5 clamps to `high_s = 3`;
    // at `x = 22` (`S = +1040.0`), modular 16-bit wrap turns S10.5 negative (`-1008.0`), clamping to `low_s = 0`!
    {
        let mut words = Vec::new();
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x0001_0001));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));

        words.extend(set_texture_image_words(0, 2, 4, TEX_ADDR));
        words.extend(set_tile_words(0, 2, 1, 0, 0, 2, 0, 0, 2, 0, 0));
        words.extend([0x26u32 << 24, 0]);
        words.extend([0x34u32 << 24, (3 * 4) << 12 | (3 * 4)]);
        words.extend(set_tile_size_words(0, 0, 0, 3 * 4, 3 * 4));

        words.extend(passthrough_1cycle);
        words.extend(set_other_modes_mode(0, 0, 0x0f0a_4000));
        // 48x48 draw: uls = 512*32 = 16384, dsdx = 24<<10 = 24576 (+24.0 texels/px -> +1664.0 at end)
        words.extend(texrect_cmd(
            false,
            0,
            0,
            0,
            48 * 4,
            48 * 4,
            512 * 32,
            512 * 32,
            24 << 10,
            24 << 10,
        ));
        let out = run_both("positive-wrap-past-1024-clamped-sign-flip", &words);
        let px = |x: usize, y: usize| -> u16 {
            let off = (y * W as usize + x) * 2;
            u16::from_be_bytes([out[off], out[off + 1]])
        };
        // x=21,y=0 -> S=+1016 (clamps to 3), T=+512 (clamps to 3) -> texel(3, 3) = 0xC631
        assert_eq!(px(21, 0), 0xC631, "pre-wrap positive S/T must clamp to high corner (3, 3)");
        // x=22,y=22 -> S=+1040 -> -1008 (clamps to 0), T=+1040 -> -1008 (clamps to 0) -> texel(0, 0) = 0xF801
        assert_eq!(px(22, 22), 0xF801, "post-1024 modular i16 wrap must clamp negative S/T to (0, 0)");
    }

    // Case 3: Negative `dsdx` / `dtdy` stepping BELOW `-1024.0` (`-512.0 -> -1664.0` on S,
    // and sub-1/32-texel fractional `dtdy = -165` crossing `-1024.0` on T over a 32-row span)
    // in `TwoCycle` + `Bilinear`, plus `G_TEXRECTFLIP` (`0x25`) and `Copy` cycle (`dsdx = 4 << 10`).
    {
        let mut words = Vec::new();
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x0001_0001));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));

        words.extend(set_texture_image_words(0, 2, 4, TEX_ADDR));
        words.extend(set_tile_words(0, 2, 1, 0, 1, 1, 2, 0, 2, 0, 0));
        words.extend([0x26u32 << 24, 0]);
        words.extend([0x34u32 << 24, (1 << 24) | ((3 * 4) << 12) | (3 * 4)]);
        words.extend(set_tile_size_words(1, 0, 0, 3 * 4, 3 * 4));

        // 3a. TwoCycle + Bilinear negative wrap below -1024.0 with fractional negative dtdy = -165 over 32 rows.
        words.extend(passthrough_2cycle);
        words.extend(set_other_modes_mode(1, 2, 0x0f0a_4000));
        words.extend(texrect_cmd(
            false,
            1,
            0,
            0,
            48 * 4,
            32 * 4,
            -512 * 32,
            -32700, // -1021.875 texels; crosses -32768 (-1024.0) around row 14 under dtdy = -165!
            -(24 << 10),
            -165,
        ));

        // 3b. G_TEXRECTFLIP (0x25) stepping S past +1024.0 down rows and T below -1024.0 across columns.
        words.extend(passthrough_1cycle);
        words.extend(set_other_modes_mode(0, 0, 0x0f0a_4000));
        words.extend(texrect_cmd(
            true,
            1,
            0,
            32 * 4,
            32 * 4,
            64 * 4,
            900 * 32,
            -900 * 32,
            16 << 10,
            -(16 << 10),
        ));

        // 3c. Copy-cycle TextureRectangle (`dsdx = 4 << 10` = 1 texel/pixel) crossing +1024.0 mid-row and down rows.
        words.extend(set_tile_words(0, 2, 1, 0, 1, 0, 2, 0, 0, 2, 0));
        words.extend(set_tile_size_words(1, 0, 0, 3 * 4, 3 * 4));
        words.extend(set_other_modes_mode(2, 0, 0));
        words.extend(texrect_cmd(
            false,
            1,
            32 * 4,
            32 * 4,
            47 * 4, // Copy cycle inclusive -> 16 columns (32..=47): S = 1016..=1031 crosses 1024!
            47 * 4, // 16 rows (32..=47): T = 960..=1185 crosses 1024!
            1016 * 32,
            960 * 32,
            4 << 10,
            15 << 10,
        ));

        let _ = run_both("negative-wrap-twocycle-bilinear-flip-and-copy", &words);
    }

    // Case 4: Spans indivisible by 32 with negative fractional gradients (`dsdx = -1040`,
    // `-32.5` S10.5 units/pixel across 3 pixels). Without preserving the wire S5.10 gradient,
    // `>> 7` endpoint flooring plus Euclidean interpolation double-floored column 2 from
    // `32` to `31` (for `s = 97`, sampling texel 0 instead of 1) and from `-32768` to `+32767`
    // (for `s = -32703`, flipping the clamped edge).
    {
        for (label, s_start) in [
            ("neg-frac-dsdx-3px-s97", 97i16),
            ("neg-frac-dsdx-3px-s-neg32703", -32703i16),
        ] {
            let mut words = Vec::new();
            words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
            words.extend([0x2f30_0000, 0]);
            words.extend(set_color_image_words(CBUF_ADDR, W));
            words.extend(set_fill_color_words(0x0001_0001));
            words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
            words.extend(set_texture_image_words(0, 2, 4, TEX_ADDR));
            // Clamped 4x4 RGBA16 tile so texel 0 (0xF801), texel 1 (0x07C1), and texel 3 (0xFFC1)
            // distinguish `32` vs `31` and `-32768` vs `+32767` unambiguously!
            words.extend(set_tile_words(0, 2, 1, 0, 2, 0, 0, 2, 0, 0, 0));
            words.extend([0x26u32 << 24, 0]);
            words.extend([0x34u32 << 24, (2 << 24) | ((3 * 4) << 12) | (3 * 4)]);
            words.extend(set_tile_size_words(2, 0, 0, 3 * 4, 3 * 4));
            words.extend(passthrough_1cycle);
            words.extend(set_other_modes_mode(0, 0, 0x0f0a_4000));
            // 3 columns (`x = 0..3`), 3 rows (`y = 0..3`), `dsdx = -1040`, `dtdy = -1040`.
            words.extend(texrect_cmd(
                false,
                2,
                0,
                0,
                3 * 4,
                3 * 4,
                s_start,
                s_start,
                -1040,
                -1040,
            ));
            let _ = run_both(label, &words);
        }
    }
}

/// Combiner-driven TMEM fetch gating on `TextureRectangle`:
/// - `OneCycle` + `G_CC_PRIMITIVE` with NO `SetTile`/`SetTileSize` and empty
///   (invalid) TMEM succeeds and paints exact `PrimColor` pixels.
/// - Same with a stale `SetTile`/`SetTileSize` pointing at invalid TMEM `0x000`
///   succeeds without reading TMEM.
/// - Controls: `OneCycle` + `G_CC_DECALRGBA` (reads `TEXEL0`) with an
///   undefined tile, or a stale tile over never-loaded TMEM, reads power-on
///   state rather than refusing.
#[test]
fn untextured_combiner_texrect_skips_tile_and_tmem_while_textured_combiner_reads_power_on() {
    const W: u32 = 16;
    const H: u32 = 16;
    const CBUF_ADDR: u32 = TARGET_ADDRESS;
    const TARGET_BYTES: usize = (W * H * 2) as usize;

    let set_color_image = [(0x3fu32 << 24) | (0 << 21) | (2 << 19) | (W - 1), CBUF_ADDR];
    let set_scissor = [0x2du32 << 24, ((W * 4) << 12) | (H * 4)];
    let set_fill_color = [0x37u32 << 24, 0x0001_0001];
    let fill_rect = [
        (0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4),
        0,
    ];
    let set_prim_color = [0x3au32 << 24, 0xF800_00FF]; // bright red RGBA8 -> RGBA5551 0xF801
    let other_one_cycle = [(0x2fu32 << 24) | (3 << 6) | (3 << 4), 0x0f0a_4000];
    let other_copy = [(0x2fu32 << 24) | (2 << 20), 0];

    let pack_combine = |rgb0: [u32; 4], alpha0: [u32; 4], rgb1: [u32; 4], alpha1: [u32; 4]| {
        let w0 = (0x3cu32 << 24)
            | ((rgb0[0] & 0x0f) << 20)
            | ((rgb0[2] & 0x1f) << 15)
            | ((alpha0[0] & 0x07) << 12)
            | ((alpha0[2] & 0x07) << 9)
            | ((rgb1[0] & 0x0f) << 5)
            | (rgb1[2] & 0x1f);
        let w1 = ((rgb0[1] & 0x0f) << 28)
            | ((rgb1[1] & 0x0f) << 24)
            | ((alpha1[0] & 0x07) << 21)
            | ((alpha1[2] & 0x07) << 18)
            | ((rgb0[3] & 0x07) << 15)
            | ((alpha0[1] & 0x07) << 12)
            | ((alpha0[3] & 0x07) << 9)
            | ((rgb1[3] & 0x07) << 6)
            | ((alpha1[1] & 0x07) << 3)
            | (alpha1[3] & 0x07);
        [w0, w1]
    };
    let g_cc_primitive = pack_combine([15, 15, 31, 3], [7, 7, 7, 3], [15, 15, 31, 3], [7, 7, 7, 3]);
    let g_cc_decal = pack_combine([15, 15, 31, 1], [7, 7, 7, 1], [15, 15, 31, 1], [7, 7, 7, 1]);
    let stale_set_tile = [(0x35u32 << 24) | (0 << 21) | (2 << 19) | (1 << 9), 0];
    let stale_set_tile_size = [0x32u32 << 24, (3 * 4) << 12 | (3 * 4)];
    let texrect = [
        (0x24u32 << 24) | ((8 * 4) << 12) | (8 * 4),
        ((2 * 4) << 12) | (2 * 4),
        0,
        ((1024u32) << 16) | 1024,
    ];

    let run_on = |words: &[u32], gpu_triangle_draw: bool| -> Result<Vec<u8>, String> {
        let mut rdram = vec![0u8; LAYOUT_BYTES as usize];
        let (mut wb, mut sess) = WgpuBackend::try_new().unwrap();
        if !gpu_triangle_draw {
            wb.disable_gpu_triangle_draw_for_test();
        }
        configure_extent(&mut wb, W, H);
        let plan = wb
            .plan_raw_dpc(sess.plan_request(capture(words.to_vec())))
            .map_err(|e| e.to_string())?;
        let cap = DeferredGuestReadCapture::new(
            plan.guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bundle = sess.finalize_and_submit(plan, cap).unwrap();
        let submission = bundle.submission();
        let prepared = wb.execute_raw_dpc(bundle).map_err(|e| e.to_string())?;
        let staged = wb.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("expected RDRAM staged write");
                };
                range
            })
            .collect();
        let _committed = sess
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let copyback = wb.committed_guest_render_target_bytes(submission);
        for (range, bytes) in staged_ranges.iter().zip(copyback.iter()) {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            rdram[s..s + l].copy_from_slice(bytes);
        }
        Ok(rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES].to_vec())
    };
    let run_wgpu = |words: &[u32]| run_on(words, true);

    // Case 1: OneCycle G_CC_PRIMITIVE with NO SetTile/SetTileSize and empty TMEM.
    let mut no_tile_words = Vec::new();
    no_tile_words.extend(set_scissor);
    no_tile_words.extend([0x2f30_0000, 0]);
    no_tile_words.extend(set_color_image);
    no_tile_words.extend(set_fill_color);
    no_tile_words.extend(fill_rect);
    no_tile_words.extend(set_prim_color);
    no_tile_words.extend(g_cc_primitive);
    no_tile_words.extend(other_one_cycle);
    no_tile_words.extend(texrect);
    let fb_no_tile = run_wgpu(&no_tile_words).expect("G_CC_PRIMITIVE texrect without SetTile must succeed");

    // Case 2: OneCycle G_CC_PRIMITIVE with stale SetTile pointing at invalid TMEM 0x000.
    let mut stale_tile_words = Vec::new();
    stale_tile_words.extend(set_scissor);
    stale_tile_words.extend([0x2f30_0000, 0]);
    stale_tile_words.extend(set_color_image);
    stale_tile_words.extend(set_fill_color);
    stale_tile_words.extend(fill_rect);
    stale_tile_words.extend(stale_set_tile);
    stale_tile_words.extend(stale_set_tile_size);
    stale_tile_words.extend(set_prim_color);
    stale_tile_words.extend(g_cc_primitive);
    stale_tile_words.extend(other_one_cycle);
    stale_tile_words.extend(texrect);
    let fb_stale_tile =
        run_wgpu(&stale_tile_words).expect("G_CC_PRIMITIVE texrect with stale tile must not read invalid TMEM");

    assert_eq!(fb_no_tile, fb_stale_tile);
    // Cross-check against ReferenceBackend (with a valid dummy tile on the reference lane so
    // ReferenceBackend's conservative validate.rs tile presence check passes) byte-for-byte.
    {
        use fn64_render::RenderConfig;
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let mut ref_words = Vec::new();
        ref_words.extend(set_scissor);
        ref_words.extend([0x2f30_0000, 0]);
        ref_words.extend(set_color_image);
        ref_words.extend(set_fill_color);
        ref_words.extend(fill_rect);
        // Load a dummy 4x4 tile at 0x0200 (distinct green color 0x07C1 so any accidental sample
        // of TMEM would immediately diverge from bright-red PrimColor 0xF801!).
        for i in 0..16usize {
            let b = 0x07C1u16.to_be_bytes();
            ref_rdram[(0x0200 + i * 2) ^ 3] = b[0];
            ref_rdram[(0x0200 + i * 2 + 1) ^ 3] = b[1];
        }
        ref_words.extend([(0x3du32 << 24) | (2 << 19) | 3, 0x0200]);
        ref_words.extend(stale_set_tile);
        ref_words.extend([0x26u32 << 24, 0]);
        ref_words.extend([0x34u32 << 24, ((3 * 4) << 12) | (3 * 4)]);
        ref_words.extend(stale_set_tile_size);
        ref_words.extend(set_prim_color);
        ref_words.extend(g_cc_primitive);
        ref_words.extend(other_one_cycle);
        ref_words.extend(texrect);
        for (i, &w) in ref_words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (ref_words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF_ADDR, true)
            .unwrap();
        let ref_fb: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();
        assert_eq!(
            fb_no_tile, ref_fb,
            "tileless G_CC_PRIMITIVE TextureRectangle must match ReferenceBackend byte-for-byte"
        );
    }

    // Case 3: End-to-end Tile1Only TextureRectangle (tile 0 unbound, tile 1 loaded with cyan
    // 0x07FF, 2-cycle: cycle 0 = PRIMITIVE, cycle 1 = wire TEXEL0 swapped -> reads tile 1).
    {
        let mut rdram = vec![0u8; LAYOUT_BYTES as usize];
        let cyan = 0x07FFu16.to_be_bytes();
        for i in 0..4usize {
            rdram[0x0200 + i * 2..0x0200 + i * 2 + 2].copy_from_slice(&cyan);
        }
        let mut words = Vec::new();
        words.extend(set_scissor);
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image);
        words.extend(set_fill_color);
        words.extend(fill_rect);
        // Load ONLY tile 1 (tmem=0x10); tile 0 has NO SetTile/SetTileSize!
        words.extend([(0x3du32 << 24) | (2 << 19) | 3, 0x0200]);
        words.extend([(0x35u32 << 24) | (2 << 19) | (1 << 9) | 16, 1 << 24]);
        words.extend([0x26u32 << 24, 0]);
        words.extend([0x34u32 << 24, (1 << 24) | ((3 * 4) << 12)]);
        words.extend([0x32u32 << 24, (1 << 24) | ((3 * 4) << 12)]);
        words.extend(set_prim_color);
        words.extend(pack_combine([15, 15, 31, 3], [7, 7, 7, 3], [15, 15, 31, 1], [7, 7, 7, 1]));
        words.extend([(0x2fu32 << 24) | (1 << 20) | (3 << 6) | (3 << 4), 0x0f0a_4000]);
        words.extend(texrect); // tile = 0 (unbound), swapped cycle-1 TEXEL0 reads tile 1!

        let (mut wb, mut sess) = WgpuBackend::try_new().unwrap();
        // The diagnostic single-tile `triangle_pipeline` shader binds only `tile0`;
        // disable it so we test the production `RdpRasterBackend` + CPU texrect path.
        wb.disable_gpu_triangle_draw_for_test();
        configure_extent(&mut wb, W, H);
        let plan = wb.plan_raw_dpc(sess.plan_request(capture(words))).unwrap();
        let cap = DeferredGuestReadCapture::new(
            plan.guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bundle = sess.finalize_and_submit(plan, cap).unwrap();
        let submission = bundle.submission();
        let prepared = wb
            .execute_raw_dpc(bundle)
            .expect("Tile1Only TextureRectangle with unbound tile0 and valid tile1 must succeed");
        let staged = wb.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("expected RDRAM staged write");
                };
                range
            })
            .collect();
        let _committed = sess
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        for (range, bytes) in staged_ranges
            .iter()
            .zip(wb.committed_guest_render_target_bytes(submission).iter())
        {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            rdram[s..s + l].copy_from_slice(bytes);
        }
        let fb = &rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES];
        for y in 2..8u32 {
            for x in 2..8u32 {
                let idx = ((y * W + x) * 2) as usize;
                let px = u16::from_be_bytes([fb[idx], fb[idx + 1]]);
                assert_eq!(px, 0x07FF, "Tile1Only texrect pixel ({x},{y}) must sample tile1 cyan");
            }
        }
    }

    // Verify pixels inside [2..8) x [2..8) are bright red (0xF801), outside are black (0x0001).
    for y in 0..H {
        for x in 0..W {
            let idx = ((y * W + x) * 2) as usize;
            let px = u16::from_be_bytes([fb_no_tile[idx], fb_no_tile[idx + 1]]);
            let expected = if (2..8).contains(&x) && (2..8).contains(&y) {
                0xF801
            } else {
                0x0001
            };
            assert_eq!(px, expected, "pixel ({x},{y}) mismatch");
        }
    }

    // Control A: OneCycle G_CC_DECALRGBA (reads TEXEL0) without SetTile reads
    // the power-on tile instead of refusing.
    let mut decal_no_tile = Vec::new();
    decal_no_tile.extend(set_scissor);
    decal_no_tile.extend([0x2f30_0000, 0]);
    decal_no_tile.extend(set_color_image);
    decal_no_tile.extend(set_fill_color);
    decal_no_tile.extend(fill_rect);
    decal_no_tile.extend(g_cc_decal);
    decal_no_tile.extend(other_one_cycle);
    decal_no_tile.extend(texrect);
    // The production CPU raster: the diagnostic GPU triangle pipeline binds no
    // tile for an undefined one (`NO_TILE_BINDING`) and decodes no I4 tile.
    let run_cpu = |words: &[u32]| run_on(words, false);
    let fb_decal_no_tile =
        run_cpu(&decal_no_tile).expect("TEXEL0 texrect without SetTile reads power-on state");
    assert_ne!(
        fb_decal_no_tile, fb_no_tile,
        "a decal over the power-on tile must draw its zero texel, not the primitive colour"
    );

    // Control B: OneCycle G_CC_DECALRGBA with a stale tile over never-loaded
    // TMEM reads power-on zero instead of refusing.
    let mut decal_invalid_tmem = Vec::new();
    decal_invalid_tmem.extend(set_scissor);
    decal_invalid_tmem.extend([0x2f30_0000, 0]);
    decal_invalid_tmem.extend(set_color_image);
    decal_invalid_tmem.extend(set_fill_color);
    decal_invalid_tmem.extend(fill_rect);
    decal_invalid_tmem.extend(stale_set_tile);
    decal_invalid_tmem.extend(stale_set_tile_size);
    decal_invalid_tmem.extend(g_cc_decal);
    decal_invalid_tmem.extend(other_one_cycle);
    decal_invalid_tmem.extend(texrect);
    let fb_decal_stale =
        run_cpu(&decal_invalid_tmem).expect("TEXEL0 texrect on never-loaded TMEM reads zero");
    // Both read zero bytes, which decode to the same transparent black
    // through the power-on tile and through the stale one.
    assert_eq!(fb_decal_stale, fb_decal_no_tile);

    // Control C: Copy cycle without SetTile (Copy always samples tile0) reads
    // the power-on tile too.
    let mut copy_no_tile = Vec::new();
    copy_no_tile.extend(set_scissor);
    copy_no_tile.extend([0x2f30_0000, 0]);
    copy_no_tile.extend(set_color_image);
    copy_no_tile.extend(set_fill_color);
    copy_no_tile.extend(fill_rect);
    copy_no_tile.extend(g_cc_primitive);
    copy_no_tile.extend(other_copy);
    copy_no_tile.extend([
        (0x24u32 << 24) | ((7 * 4) << 12) | (7 * 4),
        ((2 * 4) << 12) | (2 * 4),
        0,
        ((4 << 10) << 16) | 1024,
    ]);
    run_cpu(&copy_no_tile).expect("Copy-cycle texrect without SetTile reads power-on state");
}

/// Differential parity test vs `ReferenceBackend`:
/// - Textured-opcode shaded `RawTriangle` (`0x0e`) with `G_CC_SHADE` and a stale
///   `SetTile`/`SetTileSize` pointing at unloaded/invalid TMEM `0x000` skips TMEM
///   sampling and matches `ReferenceBackend` byte-for-byte.
/// - Shaded `RawTriangle` (`0x0c`) with 2-cycle blender `A = Shade`
///   (`G_RM_FOG_SHADE_A` + `G_RM_OPA_SURF2`) matches `ReferenceBackend` byte-for-byte
///   both when the combiner reads `Shade` AND when the combiner ignores `Shade`
///   (`G_CC_PRIMITIVE`, verifying `reads_shade` still steps the shade plane for the
///   blender).
/// - Wgpu-only controls cover power-on TMEM and rectangle blender shade
///   alpha. Unshaded triangles still refuse blender `A = Shade`.
#[test]
fn cross_backend_differential_stale_tile_triangle_and_blender_shade_alpha_fog() {
    use fn64_render::RenderConfig;

    const W: u32 = 32;
    const H: u32 = 32;
    const CBUF_ADDR: u32 = TARGET_ADDRESS;
    const TARGET_BYTES: usize = (W * H * 2) as usize;

    let set_color_image = [(0x3fu32 << 24) | (0 << 21) | (2 << 19) | (W - 1), CBUF_ADDR];
    let set_scissor = [0x2du32 << 24, ((W * 4) << 12) | (H * 4)];
    let set_fill_color = [0x37u32 << 24, 0x0001_0001];
    let fill_rect = [
        (0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4),
        0,
    ];
    let stale_set_tile = [(0x35u32 << 24) | (0 << 21) | (2 << 19) | (1 << 9), 0];
    let stale_set_tile_size = [0x32u32 << 24, (3 * 4) << 12 | (3 * 4)];
    let set_prim_color = [0x3au32 << 24, 0xF040_20FF];
    let set_fog_color = [0x38u32 << 24, 0x2080_F0FF];

    let pack_combine = |rgb0: [u32; 4], alpha0: [u32; 4], rgb1: [u32; 4], alpha1: [u32; 4]| {
        let w0 = (0x3cu32 << 24)
            | ((rgb0[0] & 0x0f) << 20)
            | ((rgb0[2] & 0x1f) << 15)
            | ((alpha0[0] & 0x07) << 12)
            | ((alpha0[2] & 0x07) << 9)
            | ((rgb1[0] & 0x0f) << 5)
            | (rgb1[2] & 0x1f);
        let w1 = ((rgb0[1] & 0x0f) << 28)
            | ((rgb1[1] & 0x0f) << 24)
            | ((alpha1[0] & 0x07) << 21)
            | ((alpha1[2] & 0x07) << 18)
            | ((rgb0[3] & 0x07) << 15)
            | ((alpha0[1] & 0x07) << 12)
            | ((alpha0[3] & 0x07) << 9)
            | ((rgb1[3] & 0x07) << 6)
            | ((alpha1[1] & 0x07) << 3)
            | (alpha1[3] & 0x07);
        [w0, w1]
    };

    // Pack an RDP split-fixed-point 4-channel attribute block (int pair, frac pair)
    // for [r, g, b, a] with horizontal dx slope and zero edge/y slope.
    let shade_block = |rgba: [i32; 4], drgba_dx: [i32; 4]| -> [u32; 16] {
        let pack_int = |v: [i32; 4]| -> [u32; 2] {
            let w0 = (((v[0] >> 16) as u16 as u32) << 16) | ((v[1] >> 16) as u16 as u32);
            let w1 = (((v[2] >> 16) as u16 as u32) << 16) | ((v[3] >> 16) as u16 as u32);
            [w0, w1]
        };
        let pack_frac = |v: [i32; 4]| -> [u32; 2] {
            let w0 = (((v[0] & 0xffff) as u32) << 16) | ((v[1] & 0xffff) as u32);
            let w1 = (((v[2] & 0xffff) as u32) << 16) | ((v[3] & 0xffff) as u32);
            [w0, w1]
        };
        let base_i = pack_int(rgba);
        let dx_i = pack_int(drgba_dx);
        let base_f = pack_frac(rgba);
        let dx_f = pack_frac(drgba_dx);
        [
            base_i[0], base_i[1], dx_i[0], dx_i[1], base_f[0], base_f[1], dx_f[0], dx_f[1],
            0, 0, 0, 0, 0, 0, 0, 0,
        ]
    };

    // Build a left-major rectangle-covering triangle [4..28) x [4..28).
    let edge_words = |opcode: u32| -> [u32; 8] {
        let yh = 4u32 * 4;
        let yl = 28u32 * 4;
        [
            (opcode << 24) | (1 << 23) | yl,
            (yl << 16) | yh,
            28u32 << 16,
            0,
            4u32 << 16,
            0,
            28u32 << 16,
            0,
        ]
    };

    let run_both = |label: &str, words: &[u32]| -> Vec<u8> {
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let start = COMMAND_START;
        let end = start + (words.len() * 4) as u32;
        for (idx, word) in words.iter().enumerate() {
            let off = start as usize + idx * 4;
            ref_rdram[off..off + 4].copy_from_slice(&word.to_ne_bytes());
        }
        ref_backend
            .process_rdp_commands(&mut ref_rdram, start, end, CBUF_ADDR, true)
            .unwrap_or_else(|e| panic!("{label}: ReferenceBackend failed: {e}"));
        let ref_fb: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();

        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let (mut wb, mut sess) = WgpuBackend::try_new().unwrap();
        wb.disable_gpu_triangle_draw_for_test();
        configure_extent(&mut wb, W, H);
        let plan = wb
            .plan_raw_dpc(sess.plan_request(capture(words.to_vec())))
            .unwrap_or_else(|e| panic!("{label}: WgpuBackend plan failed: {e}"));
        let cap = DeferredGuestReadCapture::new(
            plan.guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bundle = sess.finalize_and_submit(plan, cap).unwrap();
        let submission = bundle.submission();
        let prepared = wb
            .execute_raw_dpc(bundle)
            .unwrap_or_else(|e| panic!("{label}: WgpuBackend execute failed: {e}"));
        let staged = wb.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("{label}: expected RDRAM staged write");
                };
                range
            })
            .collect();
        let _committed = sess
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let copyback = wb.committed_guest_render_target_bytes(submission);
        for (range, bytes) in staged_ranges.iter().zip(copyback.iter()) {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            wgpu_rdram[s..s + l].copy_from_slice(bytes);
        }
        let wgpu_fb = wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES].to_vec();
        assert_eq!(
            wgpu_fb, ref_fb,
            "{label}: WgpuBackend diverged from ReferenceBackend"
        );
        wgpu_fb
    };

    let g_cc_shade = pack_combine([15, 15, 31, 4], [7, 7, 7, 4], [15, 15, 31, 4], [7, 7, 7, 4]);
    let g_cc_primitive_2c =
        pack_combine([15, 15, 31, 3], [7, 7, 7, 3], [15, 15, 31, 0], [7, 7, 7, 0]);
    let g_cc_shade_2c =
        pack_combine([15, 15, 31, 4], [7, 7, 7, 4], [15, 15, 31, 0], [7, 7, 7, 0]);
    let g_cc_decal = pack_combine([15, 15, 31, 1], [7, 7, 7, 1], [15, 15, 31, 1], [7, 7, 7, 1]);

    // Case 1: Textured-opcode shaded triangle (0x0e) with G_CC_SHADE + stale SetTile
    // pointing at unloaded TMEM 0x000. Must NOT read invalid TMEM and must match reference.
    {
        let mut words = Vec::new();
        words.extend(set_scissor);
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image);
        words.extend(set_fill_color);
        words.extend(fill_rect);
        words.extend(stale_set_tile);
        words.extend(stale_set_tile_size);
        words.extend(g_cc_shade);
        words.extend([(0x2fu32 << 24) | (3 << 6) | (3 << 4), 0x0f0a_4000]);
        words.extend(edge_words(0x0e));
        words.extend(shade_block(
            [200 << 16, 40 << 16, 20 << 16, 255 << 16],
            [0, 0, 0, 0],
        ));
        words.extend([0u32; 16]); // texture coefficients (unused by G_CC_SHADE)
        let fb = run_both("textured-opcode-g-cc-shade-stale-tmem", &words);
        assert_ne!(
            &fb[((8 * W + 6) * 2) as usize..((8 * W + 6) * 2 + 2) as usize],
            &[0x00, 0x01],
            "shaded triangle must paint non-background pixels"
        );

        // Also run WITHOUT disable_gpu_triangle_draw_for_test so GPU lowering in
        // `production/color.rs` + `rdp_raster` is exercised on the same stale-tile triangle!
        let mut gpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let (mut wb_gpu, mut sess_gpu) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wb_gpu, W, H);
        let plan = wb_gpu
            .plan_raw_dpc(sess_gpu.plan_request(capture(words.clone())))
            .unwrap();
        let cap = DeferredGuestReadCapture::new(
            plan.guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, gpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bundle = sess_gpu.finalize_and_submit(plan, cap).unwrap();
        let submission = bundle.submission();
        let prepared = wb_gpu
            .execute_raw_dpc(bundle)
            .expect("GPU-enabled lowering must also skip stale invalid TMEM on G_CC_SHADE triangle");
        let staged = wb_gpu.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("expected RDRAM staged write");
                };
                range
            })
            .collect();
        let _committed = sess_gpu
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        for (range, bytes) in staged_ranges
            .iter()
            .zip(wb_gpu.committed_guest_render_target_bytes(submission).iter())
        {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            gpu_rdram[s..s + l].copy_from_slice(bytes);
        }
        assert_eq!(
            &gpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES],
            fb.as_slice(),
            "GPU-enabled path must match CPU/ReferenceBackend byte-for-byte on stale-tile G_CC_SHADE"
        );
    }

    // Case 2 & 3: 2-cycle G_RM_FOG_SHADE_A + G_RM_OPA_SURF2 on shaded RawTriangle (0x0c)
    // across distinct shade_alpha levels (0, 96, 192, 255):
    // - Case 2: combiner reads Shade (G_CC_SHADE -> PASS2)
    // - Case 3: combiner ignores Shade (G_CC_PRIMITIVE -> PASS2), verifying the shade
    //   plane is STILL interpolated for the blender's A = Shade!
    let fog_cycle0 = (3u32 << 30) | (2u32 << 26) | (0u32 << 22) | (0u32 << 18);
    let opa_cycle1 = (0u32 << 28) | (3u32 << 24) | (0u32 << 20) | (2u32 << 16);
    let fog_other_mode = [
        (0x2fu32 << 24) | (1 << 20) | (3 << 6) | (3 << 4),
        fog_cycle0 | opa_cycle1,
    ];
    for (label, combine) in [
        ("fog-shade-a-with-g-cc-shade", g_cc_shade_2c),
        (
            "fog-shade-a-with-g-cc-primitive-combiner-ignores-shade",
            g_cc_primitive_2c,
        ),
    ] {
        let mut samples = Vec::new();
        for shade_alpha in [0i32, 96, 192, 255] {
            let mut words = Vec::new();
            words.extend(set_scissor);
            words.extend([0x2f30_0000, 0]);
            words.extend(set_color_image);
            words.extend(set_fill_color);
            words.extend(fill_rect);
            words.extend(set_prim_color);
            words.extend(set_fog_color);
            words.extend(combine);
            words.extend(fog_other_mode);
            words.extend(edge_words(0x0c));
            words.extend(shade_block(
                [240 << 16, 48 << 16, 16 << 16, shade_alpha << 16],
                [0, 0, 0, 0],
            ));
            let fb = run_both(&format!("{label}-alpha-{shade_alpha}"), &words);
            let px = fb[((12 * W + 12) * 2) as usize..((12 * W + 12) * 2 + 2) as usize].to_vec();
            samples.push(px);
        }
        assert_ne!(
            samples[0], samples[3],
            "{label}: shade_alpha=0 vs shade_alpha=255 must blend distinct fog colors"
        );
        assert_ne!(
            samples[0], samples[1],
            "{label}: intermediate shade_alpha=96 must differ from shade_alpha=0"
        );
        assert_ne!(
            samples[1], samples[2],
            "{label}: intermediate shade_alpha=192 must differ from shade_alpha=96"
        );
    }

    // Case 4: Non-zero horizontal drgba_dx shade_alpha ramp (0 -> 230 across x = 4..28) under
    // G_RM_FOG_SHADE_A + G_CC_PRIMITIVE (combiner ignores Shade). Verifies per-pixel span
    // stepping threads each pixel's exact interpolated shade_alpha into the blender.
    {
        let mut words = Vec::new();
        words.extend(set_scissor);
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image);
        words.extend(set_fill_color);
        words.extend(fill_rect);
        words.extend(set_prim_color);
        words.extend(set_fog_color);
        words.extend(g_cc_primitive_2c);
        words.extend(fog_other_mode);
        words.extend(edge_words(0x0c));
        words.extend(shade_block(
            [240 << 16, 48 << 16, 16 << 16, 0],
            [0, 0, 0, 10 << 16],
        ));

        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let (mut wb, mut sess) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wb, W, H);
        let plan = wb.plan_raw_dpc(sess.plan_request(capture(words))).unwrap();
        let cap = DeferredGuestReadCapture::new(
            plan.guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bundle = sess.finalize_and_submit(plan, cap).unwrap();
        let submission = bundle.submission();
        let prepared = wb.execute_raw_dpc(bundle).unwrap();
        let staged = wb.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("expected RDRAM staged write");
                };
                range
            })
            .collect();
        let _committed = sess
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        for (range, bytes) in staged_ranges
            .iter()
            .zip(wb.committed_guest_render_target_bytes(submission).iter())
        {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            wgpu_rdram[s..s + l].copy_from_slice(bytes);
        }
        let fb = &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES];
        // Verify exact per-pixel blend_fragment oracle at every column x in [4..28) on row y=12.
        let other_mode =
            crate::OtherMode::from_wire(fog_other_mode[0] & 0x00ff_ffff, fog_other_mode[1]);
        let blend_state = crate::BlendModeState {
            other_mode,
            blend_color_register: [0; 4],
            fog_color: [0x20, 0x80, 0xF0, 0xFF],
        };
        let prim_rgba = [0xF0u8, 0x40, 0x20, 0xFF];
        let mut prev_blue = 0u8;
        for x in 4..28u32 {
            let expected_shade_alpha = ((x - 4) * 10) as u8;
            let expected_rgba = crate::blend::blend_fragment(
                prim_rgba,
                crate::blend::unread(),
                expected_shade_alpha,
                blend_state,
                false,
            )
            .unwrap()
            .rgba;
            let expected_px = (u16::from(expected_rgba[0] >> 3) << 11)
                | (u16::from(expected_rgba[1] >> 3) << 6)
                | (u16::from(expected_rgba[2] >> 3) << 1)
                | 1;
            let idx = ((12 * W + x) * 2) as usize;
            let actual_px = u16::from_be_bytes([fb[idx], fb[idx + 1]]);
            assert_eq!(
                actual_px, expected_px,
                "horizontal shade_alpha fog ramp mismatch at x={x} (shade_alpha={expected_shade_alpha})"
            );
            let blue5 = ((actual_px >> 1) & 0x1f) as u8;
            assert!(blue5 >= prev_blue, "fog blue channel must ramp monotonically across x={x}");
            prev_blue = blue5;
        }
        assert!(prev_blue > 10, "fog ramp must reach high blue near x=27");
    }

    let run_wgpu = |words: Vec<u32>| -> Result<Vec<u8>, String> {
        let wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        let (mut wb, mut sess) = WgpuBackend::try_new().unwrap();
        wb.disable_gpu_triangle_draw_for_test();
        configure_extent(&mut wb, W, H);
        let plan = wb.plan_raw_dpc(sess.plan_request(capture(words))).unwrap();
        let cap = DeferredGuestReadCapture::new(
            plan.guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bundle = sess.finalize_and_submit(plan, cap).unwrap();
        let submission = bundle.submission();
        let prepared = wb.execute_raw_dpc(bundle).map_err(|error| error.to_string())?;
        let staged = wb.staged_guest_render_target_writes(submission);
        sess.commit_guest_render_target_writes(prepared, staged).unwrap();
        let bytes = wb.committed_guest_render_target_bytes(submission);
        Ok(bytes.iter().flat_map(|write| write.iter().copied()).collect())
    };
    let run_wgpu_err =
        |words: Vec<u32>| run_wgpu(words).expect_err("negative control must trap loudly");

    let mut bad_tmem_tri = Vec::new();
    bad_tmem_tri.extend(set_scissor);
    bad_tmem_tri.extend([0x2f30_0000, 0]);
    bad_tmem_tri.extend(set_color_image);
    bad_tmem_tri.extend(set_fill_color);
    bad_tmem_tri.extend(fill_rect);
    bad_tmem_tri.extend(stale_set_tile);
    bad_tmem_tri.extend(stale_set_tile_size);
    bad_tmem_tri.extend(g_cc_decal);
    bad_tmem_tri.extend([(0x2fu32 << 24) | (3 << 6) | (3 << 4), 0x0f0a_4000]);
    bad_tmem_tri.extend(edge_words(0x0e));
    bad_tmem_tri.extend(shade_block([255 << 16; 4], [0; 4]));
    bad_tmem_tri.extend([0u32; 16]);
    // A stale tile over never-loaded TMEM reads power-on zero.
    run_wgpu(bad_tmem_tri).expect("a TEXEL0 triangle over never-loaded TMEM reads zero");

    let mut unshaded_fog_tri = Vec::new();
    unshaded_fog_tri.extend(set_scissor);
    unshaded_fog_tri.extend([0x2f30_0000, 0]);
    unshaded_fog_tri.extend(set_color_image);
    unshaded_fog_tri.extend(set_fill_color);
    unshaded_fog_tri.extend(fill_rect);
    unshaded_fog_tri.extend(set_prim_color);
    unshaded_fog_tri.extend(set_fog_color);
    unshaded_fog_tri.extend(g_cc_primitive_2c);
    unshaded_fog_tri.extend(fog_other_mode);
    unshaded_fog_tri.extend(edge_words(0x08));
    let err = run_wgpu_err(unshaded_fog_tri);
    assert!(
        err.contains("A = Shade"),
        "expected UnsupportedBlendShadeAlpha on unshaded triangle, got: {err}"
    );

    // Keep the blender equation identical and select a known fog alpha
    // as the weight control. A nonzero weight must change the framebuffer.
    let check_rectangle = |command: &[u32]| {
        let draw = |a: u32, fog_alpha: u32| {
            let mut words = Vec::new();
            words.extend(set_scissor);
            words.extend([0x2f30_0000, 0]);
            words.extend(set_color_image);
            words.extend(set_fill_color);
            words.extend(fill_rect);
            words.extend(set_prim_color);
            words.extend([set_fog_color[0], (set_fog_color[1] & !255) | fog_alpha]);
            words.extend(g_cc_primitive_2c);
            words.extend([fog_other_mode[0], (fog_other_mode[1] & !(3 << 26)) | (a << 26)]);
            words.extend_from_slice(command);
            run_wgpu(words).expect("rectangle blender weight")
        };
        let zero = draw(1, 0);
        assert_ne!(zero, draw(1, 255), "fog weight must be observable");
        assert_eq!(draw(2, 255), zero, "rectangle shade alpha reads zero");
    };
    check_rectangle(&[
        (0x24u32 << 24) | ((8 * 4) << 12) | (8 * 4),
        ((2 * 4) << 12) | (2 * 4),
        0,
        (1024u32 << 16) | 1024,
    ]);
    check_rectangle(&[
        (0x36u32 << 24) | ((8 * 4) << 12) | (8 * 4),
        ((2 * 4) << 12) | (2 * 4),
    ]);
}

/// `FORCE_BL`, `CVG_DST_WRAP`, `IM_RD` clear, 1-cycle `P*A + M*(1-A)` with
/// `P = Combined` and `M = Framebuffer`: other-mode low bits 22 (M = 1),
/// 14 (FORCE_BL) and 8 (CVG_DST_WRAP), with bit 6 (`IM_RD`) clear.
const IMAGE_READ_DISABLED_BLEND_LOW: u32 = (1 << 22) | 0x4000 | 0x0100;

/// A half-transparent primitive colour over the clear colour.
///
/// paraLLEl-RDP's integer blender (`blender.h`) with `FORCE_BL`:
/// `a0 = 0x80 >> 3 = 16`, `a1 = !a0 & 0x1f = 15`, and
/// `(c * 16 + 16 * (15 + 1)) >> 5` over the destination `(16, 16, 16)`
/// (RGB5 `(2, 2, 2)`, `memory_interfacing.h` `decode_memory_color`, which
/// loads it whether or not `IM_RD` is set) gives `(132, 12, 128)`, i.e.
/// RGB5 `(16, 1, 16)`. Full pixel coverage stores the coverage bit set, so
/// the pixel is `0x8061`. Hand-derived, not captured.
const IMAGE_READ_DISABLED_PRIM_WIRE: u32 = 0xF808_F080;
const IMAGE_READ_DISABLED_BLENDED_RGBA16: u16 = 0x8061;

fn image_read_disabled_blend_frame() -> Rdp {
    let mut setup = Rdp::new(8, 4)
        .other_mode_low(IMAGE_READ_DISABLED_BLEND_LOW)
        // `(0 - 0) * 0 + Primitive` for colour and alpha in BOTH cycles, so
        // the program does not depend on which cycle a 1-cycle lane reads.
        .combine((0x00FF_FFFF, 0xFFFD_F6DB))
        .prim_color(IMAGE_READ_DISABLED_PRIM_WIRE)
        .triangle(Tri::flat().left_major().edges(2.0, 6.0).rows(0..3));
    // Both dithers disabled (bits 4:5 and 6:7 = 3) so the expectation is
    // the blender output truncated to RGB5.
    setup.other_mode_high = 0xf0;
    setup
}

/// **A framebuffer blend term with `IM_RD` clear reads the destination.**
///
/// Before this change both renderer lanes refused the stream with "blender
/// selects framebuffer color while IM_RD is disabled". paraLLEl-RDP loads
/// the destination colour unconditionally and forces only memory coverage to
/// full, so the half-transparent triangle mixes with the cleared pixels.
#[test]
fn raw_dpc_force_blend_without_image_read_mixes_with_the_destination() {
    let frame = image_read_disabled_blend_frame().run();
    for y in 0..3 {
        for x in 2..6 {
            frame.assert_pixel(x, y, IMAGE_READ_DISABLED_BLENDED_RGBA16);
        }
    }
    frame.assert_outside_untouched(2..6, 0..3);
}

/// A two-cycle memory blend with `IM_RD` clear that reads memory only in
/// cycle 1 (`M`, bit 20) is admitted, and its output matches
/// `fn64-render-reference` at every pixel: the identity cycle 0 leaves the
/// primitive color, and cycle 1 blends it with `FORCE_BL` exactly as the
/// one-cycle stream does.
#[test]
fn cross_backend_differential_two_cycle_memory_read_only_in_cycle_1() {
    let setup = image_read_disabled_blend_frame()
        .cycle(CycleType::Two)
        .other_mode_low((1 << 20) | 0x4000 | 0x0100);
    let (reference, frame, mismatches) = color_target_differential(setup);
    assert_eq!(
        mismatches,
        Vec::new(),
        "(x, y, reference, wgpu) per differing pixel"
    );
    assert_eq!(reference[2], IMAGE_READ_DISABLED_BLENDED_RGBA16);
    frame.assert_pixel(2, 0, IMAGE_READ_DISABLED_BLENDED_RGBA16);
}

/// Runs `setup` through `fn64-render-reference` and `WgpuBackend` and
/// returns the reference target, the wgpu frame, and every differing pixel
/// as `(x, y, reference, wgpu)`.
fn color_target_differential(setup: Rdp) -> (Vec<u16>, Frame, Vec<(u32, u32, u16, u16)>) {
    use fn64_render::RenderConfig;

    let (width, height) = (setup.width, setup.height);
    let target_bytes = (width * height * 2) as usize;
    // The reference starts with an empty scissor. Match wgpu's default
    // full target until the stream supplies an explicit scissor.
    let mut words = vec![word(0x2d, 0), ((width * 4) << 12) | (height * 4)];
    words.extend(setup.clear_words());
    words.extend(setup.draw_words());

    let mut ref_rdram = vec![0xA5u8; LAYOUT_BYTES as usize];
    for (i, &w) in words.iter().enumerate() {
        let off = COMMAND_START as usize + i * 4;
        ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
    }
    let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
    ref_backend
        .create(&RenderConfig {
            width,
            height,
            tv_type: fn64_runtime::TvType::default(),
        })
        .unwrap();
    let end = COMMAND_START + (words.len() * 4) as u32;
    ref_backend
        .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, TARGET_ADDRESS, true)
        .unwrap_or_else(|e| panic!("reference failed: {e}"));
    let reference: Vec<u16> = (0..target_bytes)
        .step_by(2)
        .map(|i| {
            let at = |offset: usize| ref_rdram[(TARGET_ADDRESS as usize + offset) ^ 3];
            u16::from_be_bytes([at(i), at(i + 1)])
        })
        .collect();

    let frame = setup.run();
    let mismatches = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .filter_map(|(x, y)| {
            let expected = reference[(y * width + x) as usize];
            let actual = frame.pixel(x, y);
            (expected != actual).then_some((x, y, expected, actual))
        })
        .collect();
    (reference, frame, mismatches)
}

/// `AA_EN` without `FORCE_BL`, `IM_RD` clear, `CVG_DST_CLAMP`, and the same
/// `P = Combined`, `M = Framebuffer` cycle: other-mode low bits 22 (M = 1)
/// and 3 (`AA_EN`).
const IMAGE_READ_DISABLED_ANTIALIAS_LOW: u32 = (1 << 22) | 0x0008;

/// The primitive colour `(248, 8, 240)` truncated to RGB5 `(31, 1, 30)` with
/// the coverage bit clear.
///
/// With `IM_RD` clear paraLLEl-RDP reads memory coverage as 7
/// (`memory_interfacing.h` `decode_memory_color`), so every covered pixel
/// overflows (`depth_test.h`) and `blend_en = force_blend` is false; the
/// final cycle returns its 1A input, the combined colour, with no blend
/// arithmetic (`blender.h` `blender`). Clamp without blending stores the
/// pixel coverage: full in the interior (bit set), four of eight samples on
/// a half-pixel edge (stored 3, bit clear). Hand-derived, not captured.
const IMAGE_READ_DISABLED_PRIM_RGBA16: u16 = 0xF87C;

/// The partial-edge triangle over the clear colour under
/// [`IMAGE_READ_DISABLED_ANTIALIAS_LOW`].
fn image_read_disabled_antialias_frame() -> Rdp {
    let mut setup =
        image_read_disabled_blend_frame().other_mode_low(IMAGE_READ_DISABLED_ANTIALIAS_LOW);
    setup.triangles = vec![Tri::flat().left_major().edges(1.5, 5.5).rows(0..3)];
    setup
}

/// **`AA_EN` without `FORCE_BL` and `IM_RD` clear bypasses the blend.**
///
/// Both lanes used to refuse this stream by name ("the blend reads memory
/// while IM_RD is disabled and AA_EN without FORCE_BL"). Every covered pixel,
/// full or partial, stores the unblended primitive colour.
#[test]
fn raw_dpc_antialias_without_force_blend_or_image_read_bypasses_the_blend() {
    let frame = image_read_disabled_antialias_frame().run();
    for y in 0..3 {
        for x in 2..5 {
            frame.assert_pixel(x, y, IMAGE_READ_DISABLED_PRIM_RGBA16 | 1);
        }
        for x in [1, 5] {
            frame.assert_pixel(x, y, IMAGE_READ_DISABLED_PRIM_RGBA16);
        }
    }
    frame.assert_outside_untouched(1..6, 0..3);
}

/// The same stream through `fn64-render-reference` and `WgpuBackend`.
#[test]
fn cross_backend_differential_antialias_without_force_blend_or_image_read() {
    let (reference, _, mismatches) =
        color_target_differential(image_read_disabled_antialias_frame());
    assert_eq!(
        mismatches,
        Vec::new(),
        "(x, y, reference, wgpu) per differing pixel"
    );
    assert_eq!(reference[1], IMAGE_READ_DISABLED_PRIM_RGBA16);
    assert_eq!(reference[2], IMAGE_READ_DISABLED_PRIM_RGBA16 | 1);
}

/// The same stream through `fn64-render-reference` and `WgpuBackend`,
/// compared over the whole target.
#[test]
fn cross_backend_differential_force_blend_without_image_read() {
    let (reference, _, mismatches) = color_target_differential(image_read_disabled_blend_frame());
    assert_eq!(
        mismatches,
        Vec::new(),
        "(x, y, reference, wgpu) per differing pixel"
    );
    assert_eq!(
        reference[2], IMAGE_READ_DISABLED_BLENDED_RGBA16,
        "the reference blends the covered pixel too"
    );
}

/// `CLR_ON_CVG` (other-mode low bit 7) added to the same stream. paraLLEl-RDP
/// forces memory coverage to 7 with `IM_RD` clear, so `pixel + 7 >= 8`
/// carries (`shaders/depth_test.h`, `shaders/blender.h` `blender`) and the
/// fragment blends exactly as without `CLR_ON_CVG`.
///
/// Scenario A is the integer-edge triangle, full coverage everywhere: the
/// reference used to keep the clear colour while wgpu blended. Scenario B
/// moves both edges half a pixel so its edge columns carry partial
/// coverage, which both lanes used to drop.
#[test]
fn cross_backend_differential_color_on_coverage_without_image_read() {
    const CLR_ON_CVG: u32 = 0x0080;
    let scenario_a = image_read_disabled_blend_frame()
        .other_mode_low(IMAGE_READ_DISABLED_BLEND_LOW | CLR_ON_CVG);
    let (reference, frame, mismatches) = color_target_differential(scenario_a);
    assert_eq!(mismatches, Vec::new(), "A: (x, y, reference, wgpu)");
    assert_eq!(reference[2], IMAGE_READ_DISABLED_BLENDED_RGBA16);
    for y in 0..3 {
        for x in 2..6 {
            frame.assert_pixel(x, y, IMAGE_READ_DISABLED_BLENDED_RGBA16);
        }
    }

    let mut non_aa = image_read_disabled_blend_frame()
        .other_mode_low(IMAGE_READ_DISABLED_BLEND_LOW | CLR_ON_CVG);
    non_aa.triangles = vec![Tri::flat().left_major().edges(1.5, 5.5).rows(0..3)];
    let (_, frame, mismatches) = color_target_differential(non_aa);
    assert_eq!(mismatches, Vec::new());
    frame.assert_pixel(1, 0, CLEAR_COLOR_RGBA16);
    assert_eq!(
        frame.pixel(5, 0) & !1,
        IMAGE_READ_DISABLED_BLENDED_RGBA16 & !1
    );

    let mut scenario_b = image_read_disabled_blend_frame()
        .other_mode_low(IMAGE_READ_DISABLED_BLEND_LOW | CLR_ON_CVG | (1 << 3));
    scenario_b.triangles = vec![Tri::flat().left_major().edges(1.5, 5.5).rows(0..3)];
    let (reference, frame, mismatches) = color_target_differential(scenario_b);
    assert_eq!(mismatches, Vec::new(), "B: (x, y, reference, wgpu)");
    // RGBA16 keeps stored coverage bit 2, so a partial edge pixel stores the
    // blended colour with that bit clear.
    let blended_rgb = IMAGE_READ_DISABLED_BLENDED_RGBA16 & !1;
    for (x, pixel) in reference.iter().take(8).enumerate() {
        if *pixel != CLEAR_COLOR_RGBA16 {
            assert_eq!(pixel & !1, blended_rgb, "row 0 column {x}");
        }
    }
    assert_eq!(
        frame.pixel(1, 0) & !1,
        blended_rgb,
        "the partial left-edge column blends"
    );
}

/// #273 end to end: an inverted or over-limit LoadTile/LoadBlock between a
/// real load and the draw that samples it is a hardware no-op on both
/// lanes. Each case must render exactly the baseline frame, so neither
/// TMEM nor the clamped tile's size changed, and the draw still ran.
/// Before the span rule, the wgpu planner refused these streams and the
/// reference backend panicked.
#[test]
fn cross_backend_differential_inverted_tmem_loads_are_hardware_no_ops() {
    use fn64_render::RenderConfig;

    const W: u32 = 32;
    const H: u32 = 16;
    const CBUF_ADDR: u32 = TARGET_ADDRESS;
    const TARGET_BYTES: usize = (W * H * 2) as usize;
    const TEX_ADDR: u32 = 0x0200;

    fn set_color_image_words(addr: u32, width: u32) -> [u32; 2] {
        [
            (0x3fu32 << 24) | (0 << 21) | (2 << 19) | (width - 1),
            addr,
        ]
    }
    fn set_fill_color_words(color: u32) -> [u32; 2] {
        [0x37u32 << 24, color]
    }
    fn fill_rect_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x36u32 << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
        ]
    }
    fn set_scissor_words(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x2du32 << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
        ]
    }
    fn pack_combine(rgb0: [u32; 4], alpha0: [u32; 4], rgb1: [u32; 4], alpha1: [u32; 4]) -> [u32; 2] {
        let w0 = (0x3cu32 << 24)
            | ((rgb0[0] & 0x0f) << 20)
            | ((rgb0[2] & 0x1f) << 15)
            | ((alpha0[0] & 0x07) << 12)
            | ((alpha0[2] & 0x07) << 9)
            | ((rgb1[0] & 0x0f) << 5)
            | (rgb1[2] & 0x1f);
        let w1 = ((rgb0[1] & 0x0f) << 28)
            | ((rgb1[1] & 0x0f) << 24)
            | ((alpha1[0] & 0x07) << 21)
            | ((alpha1[2] & 0x07) << 18)
            | ((rgb0[3] & 0x07) << 15)
            | ((alpha0[1] & 0x07) << 12)
            | ((alpha0[3] & 0x07) << 9)
            | ((rgb1[3] & 0x07) << 6)
            | ((alpha1[1] & 0x07) << 3)
            | (alpha1[3] & 0x07);
        [w0, w1]
    }
    fn set_other_modes_mode(cycle: u32, filter: u32, low: u32) -> [u32; 2] {
        let high = (cycle << 20) | (filter << 12) | (6 << 9) | (3 << 6) | (3 << 4);
        [(0x2fu32 << 24) | high, low]
    }
    fn set_texture_image_words(fmt: u32, siz: u32, width: u32, addr: u32) -> [u32; 2] {
        [
            (0x3du32 << 24) | ((fmt & 7) << 21) | ((siz & 3) << 19) | ((width - 1) & 0xfff),
            addr,
        ]
    }
    #[allow(clippy::too_many_arguments)]
    fn set_tile_words(
        fmt: u32,
        siz: u32,
        line: u32,
        tmem: u32,
        tile: u32,
        cm_t: u32,
        mask_t: u32,
        shift_t: u32,
        cm_s: u32,
        mask_s: u32,
        shift_s: u32,
    ) -> [u32; 2] {
        [
            (0x35u32 << 24)
                | ((fmt & 7) << 21)
                | ((siz & 3) << 19)
                | ((line & 0x1ff) << 9)
                | (tmem & 0x1ff),
            ((tile & 7) << 24)
                | ((cm_t & 3) << 18)
                | ((mask_t & 0xf) << 14)
                | ((shift_t & 0xf) << 10)
                | ((cm_s & 3) << 8)
                | ((mask_s & 0xf) << 4)
                | (shift_s & 0xf),
        ]
    }
    fn set_tile_size_words(tile: u32, uls: u16, ult: u16, lrs: u16, lrt: u16) -> [u32; 2] {
        [
            (0x32u32 << 24) | (u32::from(uls & 0xfff) << 12) | u32::from(ult & 0xfff),
            ((tile & 7) << 24) | (u32::from(lrs & 0xfff) << 12) | u32::from(lrt & 0xfff),
        ]
    }
    #[allow(clippy::too_many_arguments)]
    fn texrect_cmd(
        flip: bool,
        tile: u32,
        ulx: u16,
        uly: u16,
        lrx: u16,
        lry: u16,
        uls: i16,
        ult: i16,
        dsdx: i16,
        dtdy: i16,
    ) -> [u32; 4] {
        let opcode = if flip { 0x25u32 } else { 0x24u32 };
        [
            (opcode << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            ((tile & 7) << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            (u32::from(uls as u16) << 16) | u32::from(ult as u16),
            (u32::from(dsdx as u16) << 16) | u32::from(dtdy as u16),
        ]
    }
    fn load_tile_words(tile: u32, uls: u32, ult: u32, lrs: u32, lrt: u32) -> [u32; 2] {
        [(0x34u32 << 24) | uls << 12 | ult, tile << 24 | lrs << 12 | lrt]
    }
    fn load_block_words(tile: u32, uls: u32, ult: u32, lrs: u32, dxt: u32) -> [u32; 2] {
        [(0x33u32 << 24) | uls << 12 | ult, tile << 24 | lrs << 12 | dxt]
    }

    let texels: [u16; 16] = [
        0xF801, 0x07C1, 0x003F, 0xFFC1,
        0xF83F, 0x07FF, 0x8421, 0xFFFF,
        0x7801, 0x03E1, 0x001F, 0x7BE1,
        0x781F, 0x03FF, 0x4211, 0xC631,
    ];
    let mut tex_bytes = Vec::with_capacity(32);
    for px in texels {
        tex_bytes.extend_from_slice(&px.to_be_bytes());
    }

    let run_both = |name: &str, words: &[u32], blobs: &[(u32, &[u8])]| -> Vec<u8> {
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for (i, &w) in words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        for &(addr, data) in blobs {
            for (i, &b) in data.iter().enumerate() {
                ref_rdram[(addr as usize + i) ^ 3] = b;
            }
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF_ADDR, true)
            .unwrap_or_else(|e| panic!("[{name}] reference failed: {e}"));
        let expected: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();
        let ref_tmem: Vec<Option<u8>> = (0..4096u16).map(|a| ref_backend.tmem_byte(a)).collect();

        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for &(addr, data) in blobs {
            wgpu_rdram[addr as usize..addr as usize + data.len()].copy_from_slice(data);
        }
        let planned = wgpu_backend
            .plan_raw_dpc(session.plan_request(capture(words.to_vec())))
            .unwrap_or_else(|e| panic!("[{name}] wgpu plan failed: {e}"));
        let read_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound = session.finalize_and_submit(planned, read_capture).unwrap();
        let submission = bound.submission();
        let prepared = wgpu_backend
            .execute_raw_dpc(bound)
            .unwrap_or_else(|e| panic!("[{name}] wgpu execute failed: {e}"));
        let staged = wgpu_backend.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("[{name}] expected RDRAM staged write");
                };
                range
            })
            .collect();
        let committed = session
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let copyback = wgpu_backend.committed_guest_render_target_bytes(submission);
        for (range, bytes) in staged_ranges.iter().zip(copyback.iter()) {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            wgpu_rdram[s..s + l].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = session.seal_publication(committed, ready).unwrap();
        let _ = wgpu_backend.publish_raw_dpc(capsule);

        let wgpu_resident = wgpu_backend
            .color_targets()
            .unwrap()
            .residents()
            .iter()
            .find(|r| r.key().address().get() == CBUF_ADDR)
            .unwrap()
            .device_bytes()
            .device_bytes();
        assert_eq!(
            wgpu_resident,
            &expected[..],
            "[{name}] WgpuBackend resident diverged from ReferenceBackend"
        );
        assert_eq!(
            &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES],
            &expected[..],
            "[{name}] WgpuBackend guest RDRAM copyback diverged from ReferenceBackend"
        );
        // Every TMEM byte, defined or not: wrapped loads' padded tails and
        // 4 KiB / split-bank wraps must land identically in both lanes.
        for (address, reference) in ref_tmem.iter().enumerate() {
            assert_eq!(
                wgpu_backend.physical_tmem().valid_byte(address as u16),
                *reference,
                "[{name}] TMEM byte {address:#05x} diverged from ReferenceBackend"
            );
        }
        expected
    };

    let passthrough_1cycle = pack_combine([15, 15, 16, 1], [7, 7, 7, 1], [15, 15, 16, 1], [7, 7, 7, 1]);
    // Clear, load a 4x4 RGBA16 texture into tile 0 (clamped on both axes,
    // so the latched tile size bounds every sample), inject `between`,
    // then draw 24x12 pixels stepping half a texel per pixel so the clamp
    // edge is sampled.
    let stream = |between: &[[u32; 2]]| -> Vec<u32> {
        let mut words = Vec::new();
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x0001_0001));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        words.extend(set_texture_image_words(0, 2, 4, TEX_ADDR));
        words.extend(set_tile_words(0, 2, 1, 0, 0, 2, 0, 0, 2, 0, 0));
        words.extend([0x26u32 << 24, 0]);
        words.extend(load_tile_words(0, 0, 0, 3 * 4, 3 * 4));
        for command in between {
            words.extend([0x26u32 << 24, 0]);
            words.extend(command);
        }
        words.extend(passthrough_1cycle);
        words.extend(set_other_modes_mode(0, 0, 0x0f0a_4000));
        words.extend(texrect_cmd(false, 0, 0, 0, 24 * 4, 12 * 4, 0, 0, 1 << 9, 1 << 9));
        words
    };

    let blobs: &[(u32, &[u8])] = &[(TEX_ADDR, &tex_bytes)];
    let baseline = run_both("baseline", &stream(&[]), blobs);
    assert!(
        baseline.chunks_exact(2).any(|px| px != [0x00, 0x01]),
        "the baseline texrect must draw over the clear colour"
    );
    for (label, between) in [
        ("load-tile-inverted-t", vec![load_tile_words(0, 0, 3 * 4, 3 * 4, 2 * 4)]),
        ("load-tile-zero-width", vec![load_tile_words(0, 4 * 4, 0, 3 * 4, 0)]),
        ("load-block-zero-count", vec![load_block_words(0, 5, 0, 4, 0)]),
        ("load-block-inverted-over-2048", vec![load_block_words(0, 5, 0, 0, 0)]),
        ("load-block-2049-texels", vec![load_block_words(0, 0, 0, 2048, 0)]),
        (
            "all-five-in-a-row",
            vec![
                load_tile_words(0, 0, 3 * 4, 3 * 4, 2 * 4),
                load_tile_words(0, 4 * 4, 0, 3 * 4, 0),
                load_block_words(0, 5, 0, 4, 0),
                load_block_words(0, 5, 0, 0, 0),
                load_block_words(0, 0, 0, 2048, 0),
            ],
        ),
    ] {
        let out = run_both(label, &stream(&between), blobs);
        assert_eq!(
            out, baseline,
            "[{label}] a no-op load must leave TMEM and the tile size as the real load left them"
        );
    }

    // The wrapped real case: integer S 1023 down to 0 loads
    // ((0 - 1023) + 1) & 0xfff == 3074 IA8 texels from texel 1023 onward.
    // An RGBA16 render tile (the GPU sampler's one direct format)
    // reinterprets TMEM bytes 0..8, which must hold exactly what an
    // ordinary 8-texel LoadBlock of texels 1023..=1030 puts there
    // (LoadTile's 10.2 S field cannot name texel 1030).
    const WIDE_ADDR: u32 = 0x2800;
    // 6 KiB: the wrapped blocks below read texels 5117 onward. The high
    // nibble mixes in the address's upper bits, so a source offset that
    // lost a 256-byte multiple (a truncated TL) reads different bytes.
    let wide: Vec<u8> = (0..0x1800u32)
        .map(|index| ((index.wrapping_mul(37) ^ 0x5a ^ (index >> 8).wrapping_mul(0x4d)) as u8) | 0x0f)
        .collect();
    let wide_stream_with = |format: u32, image_width: u32, load_tmem: u32, load: [u32; 2]| {
        let mut words = Vec::new();
        words.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image_words(CBUF_ADDR, W));
        words.extend(set_fill_color_words(0x0001_0001));
        words.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        words.extend(set_texture_image_words(format, 1, image_width, WIDE_ADDR));
        words.extend(set_tile_words(format, 1, 1, load_tmem, 1, 2, 0, 0, 2, 0, 0));
        words.extend([0x26u32 << 24, 0]);
        words.extend(load);
        words.extend(set_tile_words(0, 2, 1, 0, 2, 2, 0, 0, 2, 0, 0));
        words.extend(set_tile_size_words(2, 0, 0, 3 * 4, 0));
        words.extend(passthrough_1cycle);
        words.extend(set_other_modes_mode(0, 0, 0x0f0a_4000));
        words.extend(texrect_cmd(false, 2, 0, 0, 8 * 4, 4 * 4, 0, 0, 1 << 10, 1 << 10));
        words
    };
    let wide_stream_from =
        |image_width: u32, load: [u32; 2]| wide_stream_with(3, image_width, 0, load);
    let wide_stream = |load: [u32; 2]| wide_stream_from(1024, load);
    let wide_blobs: &[(u32, &[u8])] = &[(WIDE_ADDR, &wide)];
    let ordinary = run_both(
        "load-block-ordinary-8-texels",
        &wide_stream(load_block_words(1, 1023, 0, 1030, 0)),
        wide_blobs,
    );
    assert!(
        ordinary.chunks_exact(2).any(|px| px != [0x00, 0x01]),
        "the ordinary-load texrect must draw over the clear colour"
    );
    let wrapped = run_both(
        "load-tile-inverted-s-wraps-to-3074-texels",
        &wide_stream(load_tile_words(1, 1023 << 2, 0, 0, 0)),
        wide_blobs,
    );
    assert_eq!(
        wrapped, ordinary,
        "an inverted-S LoadTile is a real load of its wrapped width from low S onward"
    );

    // A wrapped LoadBlock, sl 4093 down to sh 0: ((0 - 4093) + 1) & 0xfff
    // == 4 IA8 texels, one DMA word. Its first word is transfer row 0
    // whatever TL is, so TL's parity must not exchange it: TL 1 on a
    // 1024-wide image, and TL 1024 (a 12-bit row, paraLLEl-RDP
    // `rdp_device.cpp` 644) on a 1-wide image, both start at texel 5117 and
    // must match an even-TL block of the same texels.
    let even_tl = run_both(
        "load-block-even-tl-texels-5117-onward",
        &wide_stream(load_block_words(1, 1021, 4, 1024, 0)),
        wide_blobs,
    );
    assert!(
        even_tl.chunks_exact(2).any(|px| px != [0x00, 0x01]),
        "the even-TL texrect must draw over the clear colour"
    );
    for (label, image_width, low_t) in [
        ("load-block-wrapped-odd-tl", 1024, 1),
        ("load-block-wrapped-twelve-bit-tl", 1, 1024),
    ] {
        let out = run_both(
            label,
            &wide_stream_from(image_width, load_block_words(1, 4093, low_t, 0, 0)),
            wide_blobs,
        );
        assert_eq!(out, even_tl, "[{label}] TL parity must not exchange the block's first word");
    }
    // TL 1024 on the 1-wide image reads texel 5117 onward. A TL truncated to
    // ten bits (0) would read texel 4093 onward, whose bytes differ here,
    // so it must not reproduce the even-TL frame.
    assert_ne!(wide[4093..4101], wide[5117..5125]);
    let truncated = run_both(
        "load-block-wrapped-tl-0-texels-4093-onward",
        &wide_stream_from(1, load_block_words(1, 4093, 0, 0, 0)),
        wide_blobs,
    );
    assert_ne!(truncated, even_tl, "TL 1024 must not read as TL 0");

    // An I8 block from TMEM word 511, sl 4081 down to sh 0: 16 texels, two
    // words, landing on words 511 and 0. Words 1..=510 stay undefined in
    // both lanes (the all-byte TMEM comparison), and the render tile reads
    // word 0.
    run_both(
        "load-block-wraps-from-word-511-to-word-0",
        &wide_stream_with(4, 1024, 511, load_block_words(1, 4081, 0, 0, 0)),
        wide_blobs,
    );

    // An RGBA32 LoadTile through a 32-bit tile at TMEM word 255, line 1:
    // row 0 fills the last low-half slots and row 1 starts at byte 2048, so
    // it wraps to the start of its bank. Compared as TMEM bytes alone (the
    // GPU sampler reads only RGBA16).
    let mut split = Vec::new();
    split.extend(set_scissor_words(0, 0, (W * 4) as u16, (H * 4) as u16));
    split.extend([0x2f30_0000, 0]);
    split.extend(set_color_image_words(CBUF_ADDR, W));
    split.extend(set_fill_color_words(0x0001_0001));
    split.extend(fill_rect_words(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
    split.extend(set_texture_image_words(0, 3, 4, WIDE_ADDR));
    split.extend(set_tile_words(0, 3, 1, 255, 1, 2, 0, 0, 2, 0, 0));
    split.extend([0x26u32 << 24, 0]);
    split.extend(load_tile_words(1, 0, 0, 3 * 4, 4));
    run_both("rgba32-load-tile-row-wraps-its-bank", &split, wide_blobs);

    // An RGBA32 LoadBlock of 1,026 texels (sl 0, sh 1025): only the first
    // 1,024 land (paraLLEl-RDP `update_tmem_32`), so texels 1024 and 1025,
    // whose bytes differ from texels 0 and 1, must not overwrite them.
    assert_ne!(wide[0..8], wide[4096..4104]);
    let mut block32 = split[..10].to_vec();
    block32.extend(set_texture_image_words(0, 3, 1026, WIDE_ADDR));
    block32.extend(set_tile_words(0, 3, 0, 0, 1, 2, 0, 0, 2, 0, 0));
    block32.extend([0x26u32 << 24, 0]);
    block32.extend(load_block_words(1, 0, 0, 1025, 0));
    run_both("rgba32-load-block-of-1026-texels-lands-1024", &block32, wide_blobs);

    // Exercise the low half, the first repeated word and two full TMEM passes.
    assert_ne!(wide[..2], wide[1024..1026]);
    for (name, base, first, last) in [
        ("tlut-low-half", 256, 0, 256),
        ("tlut-last-writer", 511, 7, 519),
        ("tlut-two-passes", 256, 0, 1023),
    ] {
        let mut words = split[..10].to_vec();
        words.extend(set_texture_image_words(0, 2, 1, WIDE_ADDR));
        words.extend(set_tile_words(0, 0, 0, base, 7, 2, 0, 0, 2, 0, 0));
        words.extend([0x26u32 << 24, 0]);
        words.extend([0x30u32 << 24 | first << 14, 7 << 24 | last << 14]);
        run_both(name, &words, wide_blobs);
    }

    // #329: 32-bit source, 16-bit load tile. Compare every byte and its
    // validity across odd widths, overlapping rows and the full TMEM wrap.
    for (name, line, base, load) in [
        ("mirror-tile-padded", 3, 0, load_tile_words(1, 4, 4, 20, 8)),
        ("mirror-tile-overlap", 1, 3, load_tile_words(1, 0, 0, 28, 8)),
        ("mirror-tile-wrap", 2, 511, load_tile_words(1, 0, 0, 20, 4)),
        ("mirror-block-tail", 0, 511, load_block_words(1, 0, 0, 4, 0x3ff)),
        ("mirror-block-long", 0, 5, load_block_words(1, 0, 0, 1025, 0)),
    ] {
        let mut words = split[..10].to_vec();
        words.extend(set_texture_image_words(0, 3, 8, WIDE_ADDR));
        words.extend(set_tile_words(0, 2, line, base, 1, 2, 0, 0, 2, 0, 0));
        words.extend([0x26u32 << 24, 0]);
        words.extend(load);
        run_both(name, &words, wide_blobs);
    }

    // Strided blocks (line 1, DXT 0x800), compared as TMEM bytes alone.
    // Words a block steps over stay undefined in both lanes, and words whose
    // destination relative to the tile base passes the end of TMEM do not
    // land (`landed_block_words`).
    let strided = |format: u32, size: u32, tmem: u32, texels: u32| {
        let mut words = split[..10].to_vec();
        words.extend(set_texture_image_words(format, size, texels, WIDE_ADDR));
        words.extend(set_tile_words(format, size, 1, tmem, 1, 2, 0, 0, 2, 0, 0));
        words.extend([0x26u32 << 24, 0]);
        words.extend(load_block_words(1, 0, 0, texels - 1, 0x800));
        words
    };
    run_both("load-block-strided-steps-over-words-1-3-5", &strided(4, 1, 0, 32), wide_blobs);
    run_both("load-block-strided-from-511-steps-over-word-0", &strided(4, 1, 511, 16), wide_blobs);
    run_both("rgba32-load-block-strided-lands-171-words", &strided(0, 3, 0, 1026), wide_blobs);
    run_both("rgba16-load-block-strided-lands-256-words", &strided(0, 2, 0, 1200), wide_blobs);
}

fn run_raw_dpc_wgpu(
    width: u32,
    height: u32,
    cbuf_addr: u32,
    cbuf_bytes: usize,
    words: &[u32],
    blobs: &[(u32, &[u8])],
) -> Vec<u8> {
    let (mut wb, mut sess) = WgpuBackend::try_new().unwrap();
    wb.disable_gpu_triangle_draw_for_test();
    configure_extent(&mut wb, width, height);
    let mut rdram = vec![0u8; LAYOUT_BYTES as usize];
    for &(addr, data) in blobs {
        let start = addr as usize;
        rdram[start..start + data.len()].copy_from_slice(data);
    }
    let planned = wb
        .plan_raw_dpc(sess.plan_request(capture(words.to_vec())))
        .expect("plan_raw_dpc");
    let read_capture = DeferredGuestReadCapture::new(
        planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                let s = read.range().start().get() as usize;
                let l = read.range().len() as usize;
                CapturedGuestRead::try_new(*read, rdram[s..s + l].to_vec()).unwrap()
            })
            .collect(),
    );
    let bound = sess.finalize_and_submit(planned, read_capture).unwrap();
    let submission = bound.submission();
    let prepared = wb.execute_raw_dpc(bound).expect("execute_raw_dpc");
    let staged = wb.staged_guest_render_target_writes(submission);
    let staged_ranges: Vec<_> = staged
        .iter()
        .map(|write| {
            let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region() else {
                panic!("expected RDRAM staged write");
            };
            range
        })
        .collect();
    let _committed = sess
        .commit_guest_render_target_writes(prepared, staged)
        .unwrap();
    let copyback = wb.committed_guest_render_target_bytes(submission);
    for (range, bytes) in staged_ranges.iter().zip(copyback.iter()) {
        let s = range.start().get() as usize;
        let l = range.len() as usize;
        rdram[s..s + l].copy_from_slice(bytes);
    }
    rdram[cbuf_addr as usize..cbuf_addr as usize + cbuf_bytes].to_vec()
}

#[test]
fn hw3b_raw_dpc_index8_copy_texrect_with_and_without_tlut() {
    const W: u32 = 16;
    const H: u32 = 4;
    const CBUF: u32 = TARGET_ADDRESS;
    const TEX: u32 = 0x0400;
    const TLUT: u32 = 0x0600;

    // 8 CI8 texels: indices 0..8
    let tex_bytes: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
    // 8 RGBA16 TLUT entries; entry 2 has high byte 0x80 and bit 0 = 0 (proves
    // 8BPP Copy ALPHA_COMPARE_EN compares byte value against blend_alpha, not bit 0!).
    let tlut_words: [u16; 8] = [
        0x1001, 0x2000, 0x8000, 0x9001, 0xa000, 0xb001, 0xc000, 0xd001,
    ];
    let tlut_bytes: Vec<u8> = tlut_words.iter().flat_map(|w| w.to_be_bytes()).collect();

    let build = |en_tlut: bool, alpha_compare: bool| {
        let mut words = Vec::new();
        words.extend([(0x2du32 << 24), ((W * 4) << 12) | (H * 4)]);
        words.extend([0x2f30_0000, 0]);
        // SetColorImage: fmt=2 (CI), siz=1 (8BPP), width=W
        words.extend([(0x3fu32 << 24) | (2 << 21) | (1 << 19) | (W - 1), CBUF]);
        words.extend([0x37u32 << 24, 0x5555_5555]);
        words.extend([
            (0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4),
            0,
        ]);
        // Load 8-entry TLUT into high TMEM word 256 (canonical 4-bit SetTile).
        words.extend([(0x3du32 << 24) | (2 << 19), TLUT]);
        words.extend([(0x35u32 << 24) | 256, 7 << 24]);
        words.extend([0x26u32 << 24, 0]);
        words.extend([0x30u32 << 24, (7 << 24) | (7 << 14)]);
        // Load 8 CI8 texels into TMEM word 0 via tile 0.
        words.extend([(0x3du32 << 24) | (2 << 21) | (1 << 19) | 7, TEX]);
        words.extend([(0x35u32 << 24) | (2 << 21) | (1 << 19) | (1 << 9), 0]);
        words.extend([0x26u32 << 24, 0]);
        words.extend([0x34u32 << 24, (7 * 4) << 12]);
        // SetBlendColor alpha = 0x80 for threshold compare.
        words.extend([0x39u32 << 24, 0x0000_0080]);
        // Copy mode (2 << 20), optional EN_TLUT (2 << 14), optional ALPHA_COMPARE_EN (1).
        let high = (2 << 20) | if en_tlut { 2 << 14 } else { 0 } | (3 << 6) | (3 << 4);
        let low = if alpha_compare { 1 } else { 0 };
        words.extend([(0x2fu32 << 24) | high, low]);
        // G_TEXRECT over x=0..8, y=0..1 (dsdx = 4 << 10 for Copy 4px/step).
        words.extend([
            (0x24u32 << 24) | ((7 * 4) << 12),
            0,
            0,
            ((4u32 << 10) << 16) | (1 << 10),
        ]);
        words
    };

    let blobs: &[(u32, &[u8])] = &[(TEX, &tex_bytes), (TLUT, &tlut_bytes)];
    let tlut_no_ac = run_raw_dpc_wgpu(W, H, CBUF, (W * H) as usize, &build(true, false), blobs);
    assert_eq!(
        &tlut_no_ac[..8],
        &[0x10, 0x20, 0x80, 0x90, 0xa0, 0xb0, 0xc0, 0xd0],
        "8BPP Copy with EN_TLUT copies high byte of each TLUT entry"
    );

    let tlut_ac = run_raw_dpc_wgpu(W, H, CBUF, (W * H) as usize, &build(true, true), blobs);
    assert_eq!(
        &tlut_ac[..8],
        &[0x55, 0x55, 0x80, 0x90, 0xa0, 0xb0, 0xc0, 0xd0],
        "8BPP Copy ALPHA_COMPARE_EN compares byte value >= 0x80 even when TLUT bit 0 == 0"
    );

    let raw_no_tlut = run_raw_dpc_wgpu(W, H, CBUF, (W * H) as usize, &build(false, false), blobs);
    assert_eq!(
        &raw_no_tlut[..8],
        &tex_bytes,
        "8BPP Copy without EN_TLUT copies raw TMEM bytes"
    );
}

#[test]
fn hw3b_raw_dpc_bits32_tile_under_en_tlut_reads_low_tmem_high_byte() {
    const W: u32 = 8;
    const H: u32 = 4;
    const CBUF: u32 = TARGET_ADDRESS;
    const TEX: u32 = 0x0400;
    const TLUT: u32 = 0x0600;

    // 4-entry RGBA16 TLUT: entry 0 = black, entry 1 = red, entry 2 = green, entry 3 = blue.
    let tlut_words: [u16; 4] = [0x0001, 0xf801, 0x07c1, 0x003f];
    let tlut_bytes: Vec<u8> = tlut_words.iter().flat_map(|w| w.to_be_bytes()).collect();
    // 2x1 RGBA32 texels whose high bytes (R in low TMEM) are 1 (red) and 3 (blue).
    let tex_bytes: [u8; 8] = [0x01, 0xaa, 0xbb, 0xcc, 0x03, 0x11, 0x22, 0x33];

    let mut words = Vec::new();
    words.extend([(0x2du32 << 24), ((W * 4) << 12) | (H * 4)]);
    words.extend([0x2f30_0000, 0]);
    words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), CBUF]);
    words.extend([0x37u32 << 24, 0x0001_0001]);
    words.extend([
        (0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4),
        0,
    ]);
    // Load 4-entry TLUT at high TMEM word 256.
    words.extend([(0x3du32 << 24) | (2 << 19), TLUT]);
    words.extend([(0x35u32 << 24) | 256, 7 << 24]);
    words.extend([0x26u32 << 24, 0]);
    words.extend([0x30u32 << 24, (7 << 24) | (3 << 14)]);
    // Load 2x1 Bits32 texels into TMEM word 0 via tile 0.
    words.extend([(0x3du32 << 24) | (3 << 19) | 1, TEX]);
    words.extend([(0x35u32 << 24) | (3 << 19) | (1 << 9), 0]);
    words.extend([0x26u32 << 24, 0]);
    words.extend([0x34u32 << 24, (1 * 4) << 12]);
    // Passthrough TEXEL0 combiner.
    words.extend([
        (0x3cu32 << 24) | (15 << 20) | (16 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 16,
        (15 << 28) | (15 << 24) | (7 << 21) | (7 << 18) | (1 << 15) | (7 << 12) | (1 << 9) | (1 << 6) | (7 << 3) | 1,
    ]);
    // OneCycle + EN_TLUT (RGBA16) + G_CD_DISABLE + G_AD_DISABLE.
    words.extend([(0x2fu32 << 24) | (2 << 14) | (3 << 6) | (3 << 4), 0]);
    words.extend([
        (0x24u32 << 24) | ((2 * 4) << 12) | (1 * 4),
        0,
        0,
        (1024u32 << 16) | 1024,
    ]);

    let out = run_raw_dpc_wgpu(
        W,
        H,
        CBUF,
        (W * H * 2) as usize,
        &words,
        &[(TEX, &tex_bytes), (TLUT, &tlut_bytes)],
    );
    assert_eq!(u16::from_be_bytes([out[0], out[1]]), 0xf801);
    assert_eq!(u16::from_be_bytes([out[2], out[3]]), 0x003f);
}

#[test]
fn hw3b_raw_dpc_fill_rectangle_lod_fraction_zero_and_rectangle_depth() {
    const W: u32 = 8;
    const H: u32 = 4;
    const CBUF: u32 = TARGET_ADDRESS;
    const ZBUF: u32 = 0x3000;

    let mut words = Vec::new();
    words.extend([(0x2du32 << 24), ((W * 4) << 12) | (H * 4)]);
    // Clear Z buffer to max depth (0xfffc).
    words.extend([0x2f30_0000, 0]);
    words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), ZBUF]);
    words.extend([0x37u32 << 24, 0xfffc_fffc]);
    words.extend([(0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4), 0]);
    // Clear Color buffer to black and bind Z image.
    words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), CBUF]);
    words.extend([0x3eu32 << 24, ZBUF]);
    words.extend([0x37u32 << 24, 0x0001_0001]);
    words.extend([(0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4), 0]);

    // Combiner: RGB = (PRIM - ENV) * LOD_FRACTION[13] + ENV -> since LOD_FRACTION == 0
    // on FillRectangle, this must output ENV (pure red 0xf800), not PRIM (blue)!
    // Color C slot = 13 is LodFraction; Alpha C slot = 0 is LodFraction.
    words.extend([
        (0x3cu32 << 24) | (3 << 20) | (13 << 15) | (7 << 12) | (0 << 9) | (3 << 5) | 13,
        (5 << 28) | (5 << 24) | (7 << 21) | (0 << 18) | (5 << 15) | (7 << 12) | (5 << 9) | (5 << 6) | (7 << 3) | 5,
    ]);
    words.extend([0x3au32 << 24, 0x0000_f8ff]); // PRIM = blue
    words.extend([0x3bu32 << 24, 0xf800_00ff]); // ENV = red

    // Draw NEAR red FillRectangle at Z = 0x1000 with Z_SOURCE_SEL | Z_CMP | Z_UPD.
    let z_low = (1 << 2) | (1 << 4) | (1 << 5) | 0x0f0a_0000;
    words.extend([(0x2fu32 << 24) | (3 << 6) | (3 << 4), z_low]);
    words.extend([0x2eu32 << 24, 0x1000_0000]); // SetPrimDepth z = 0x1000
    words.extend([(0x36u32 << 24) | ((4 * 4) << 12) | (2 * 4), 0]);

    // Draw FAR green FillRectangle at Z = 0x4000 covering x=0..8:
    // x=0..4 must fail Z compare (stay red), x=4..8 must pass (become green).
    words.extend([0x3bu32 << 24, 0x00f8_00ff]); // ENV = green
    words.extend([0x2eu32 << 24, 0x4000_0000]); // SetPrimDepth z = 0x4000
    words.extend([(0x36u32 << 24) | ((8 * 4) << 12) | (2 * 4), 0]);

    let out = run_raw_dpc_wgpu(W, H, CBUF, (W * H * 2) as usize, &words, &[]);
    // Near region x=0..4 kept red (and evaluated LOD_FRACTION as 0, not PRIM blue).
    assert_eq!(u16::from_be_bytes([out[0], out[1]]), 0xf801);
    assert_eq!(u16::from_be_bytes([out[6], out[7]]), 0xf801);
    // Unoccluded region x=4..8 passed Z compare and drew green.
    assert_eq!(u16::from_be_bytes([out[8], out[9]]), 0x07c1);
}

#[test]
fn hw3b_raw_dpc_texrect_rgb_dither_is_screen_space_registered() {
    const W: u32 = 8;
    const H: u32 = 8;
    const CBUF: u32 = TARGET_ADDRESS;

    let mut words = Vec::new();
    words.extend([(0x2du32 << 24), ((W * 4) << 12) | (H * 4)]);
    words.extend([0x2f30_0000, 0]);
    words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), CBUF]);
    words.extend([0x37u32 << 24, 0x0001_0001]);
    words.extend([(0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4), 0]);
    // Solid PRIM color with low 3 bits = 4 on R (132 = 16*8+4).
    words.extend([0x3au32 << 24, 0x8400_00ff]);
    words.extend([
        (0x3cu32 << 24) | (15 << 20) | (16 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 16,
        (15 << 28) | (15 << 24) | (7 << 21) | (7 << 18) | (3 << 15) | (7 << 12) | (3 << 9) | (3 << 6) | (7 << 3) | 3,
    ]);
    // OneCycle + MagicSquare RGB dither (0 << 6) + G_AD_DISABLE (3 << 4).
    words.extend([(0x2fu32 << 24) | (3 << 4), 0]);
    // Draw TextureRectangle at non-zero screen offset (x=1..5, y=1..5).
    words.extend([
        (0x24u32 << 24) | ((5 * 4) << 12) | (5 * 4),
        ((1 * 4) << 12) | (1 * 4),
        0,
        (1024u32 << 16) | 1024,
    ]);

    let out = run_raw_dpc_wgpu(W, H, CBUF, (W * H * 2) as usize, &words, &[]);
    for y in 1..5u32 {
        for x in 1..5u32 {
            let idx = ((y * W + x) * 2) as usize;
            let actual_r5 = u16::from_be_bytes([out[idx], out[idx + 1]]) >> 11;
            let threshold = crate::rgb_dither::ordered_tile_value(
                crate::RgbDither::MagicSquare,
                x as i32,
                y as i32,
            );
            let expected_r5 = 16u16 + u16::from(4 > threshold);
            assert_eq!(
                actual_r5, expected_r5,
                "MagicSquare dither at screen ({x},{y}) must use screen-space coordinates"
            );
        }
    }
}

#[test]
fn rdram_edge_short_z_image_compares_fill_and_texrect_against_zero() {
    const W: u32 = 8;
    const H: u32 = 4;
    const CBUF: u32 = TARGET_ADDRESS;
    // Exactly 1 resident depth row (8 pixels * 2 bytes = 16 bytes) at end of RDRAM.
    const SHORT_ZBUF: u32 = LAYOUT_BYTES - (W * 2);

    let build = |use_texrect: bool, draw_bottom_row: u32| -> Vec<u32> {
        let mut words = Vec::new();
        words.extend([(0x2du32 << 24), ((W * 4) << 12) | (H * 4)]);
        words.extend([0x2f30_0000, 0]);
        // Clear the 1-row Z image to max depth (0xfffc) via FillRectangle on row 0.
        words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), SHORT_ZBUF]);
        words.extend([0x37u32 << 24, 0xfffc_fffc]);
        words.extend([(0x36u32 << 24) | (((W - 1) * 4) << 12), 0]);
        words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), CBUF]);
        words.extend([0x3eu32 << 24, SHORT_ZBUF]);
        words.extend([0x37u32 << 24, 0x0001_0001]);
        words.extend([(0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4), 0]);
        // Solid PRIM passthrough combiner.
        words.extend([0x3au32 << 24, 0xf800_00ff]);
        words.extend([
            (0x3cu32 << 24) | (15 << 20) | (16 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 16,
            (15 << 28)
                | (15 << 24)
                | (7 << 21)
                | (7 << 18)
                | (3 << 15)
                | (7 << 12)
                | (3 << 9)
                | (3 << 6)
                | (7 << 3)
                | 3,
        ]);
        // OneCycle + Z_SOURCE_SEL | Z_CMP | Z_UPD.
        let z_low = (1 << 2) | (1 << 4) | (1 << 5) | 0x0f0a_0000;
        words.extend([(0x2fu32 << 24) | (3 << 6) | (3 << 4), z_low]);
        words.extend([0x2eu32 << 24, 0x1000_0000]);
        if use_texrect {
            let lower_right = (((W - 1) * 4) << 12) | ((H - 1) * 4);
            words.extend([
                0x3d10_0000 | ((H - 1) << 10) | (W - 1),
                0x800,
                0x3510_0400,
                0,
                0x3400_0000,
                lower_right,
                0x3200_0000,
                lower_right,
            ]);
            words.extend([
                (0x24u32 << 24) | ((W * 4) << 12) | (draw_bottom_row * 4),
                0,
                0,
                (1024u32 << 16) | 1024,
            ]);
        } else {
            words.extend([(0x36u32 << 24) | ((W * 4) << 12) | (draw_bottom_row * 4), 0]);
        }
        words
    };

    for use_texrect in [false, true] {
        // Row 0 fits inside the 1-row Z image and must execute cleanly.
        let ok_words = build(use_texrect, 1);
        let out = run_raw_dpc_wgpu(W, H, CBUF, (W * H * 2) as usize, &ok_words, &[]);
        assert_eq!(
            u16::from_be_bytes([out[0], out[1]]),
            0xf801,
            "use_texrect={use_texrect}: row 0 must succeed against 1-row Z image"
        );

        let words = build(use_texrect, 2);
        let overhang = run_raw_dpc_wgpu(W, H, CBUF, (W * H * 2) as usize, &words, &[]);
        assert_eq!(overhang, out, "positive Z fails against unpopulated memory");
        super::depth_boundary_tests::compare_edge_rectangles(words);

        // Reverse the overhang. Clear both Z rows before comparing the
        // second row, where only half the color pixels are backed.
        let mut short_color = build(use_texrect, 2);
        short_color[5] = 0x3800;
        short_color[8] |= 4;
        short_color[11] = LAYOUT_BYTES - (W * 3);
        short_color[13] = 0x3800;
        super::depth_boundary_tests::compare_edge_rectangles(short_color);
    }

    // Direct bounds-safety guard on RectangleDepth::passes/commit for out-of-range pixel_index.
    let mut cells = [crate::targets::DepthCell::drawn(0x1000, 0); 8];
    let mut depth = crate::targets::RectangleDepth {
        cells: crate::targets::DepthCells::ReadWrite(&mut cells),
        compare: true,
        mode: crate::state::DepthMode::Opaque,
        source_is_primitive: true,
        prim_depth: Some(crate::state::PrimDepth::from_wire(0x0800_0000)),
    };
    assert!(!depth.passes(99, crate::Coverage::FULL, crate::Coverage::FULL, true));
    depth.commit(99);
}

#[test]
fn cross_backend_differential_two_cycle_memory_handoff() {
    for (selectors, flags) in [
        (1 << 22, 0x4000),
        (1 << 30, 0x0008),
        ((1 << 22) | (1 << 20), 0x4000),
        ((3 << 26) | (1 << 22), 0x0008),
        ((1 << 22) | (1 << 18), 0x4000),
        ((1 << 22) | (1 << 16), 0x4000),
        ((1 << 30) | (3 << 26) | (3 << 22), 0x0008),
        ((1 << 30) | (3 << 26) | (3 << 22) | (1 << 16), 0x4000),
    ] {
        let setup = image_read_disabled_blend_frame()
            .cycle(CycleType::Two)
            .other_mode_low(selectors | flags | 0x0100);
        let (_, frame, mismatches) = color_target_differential(setup);
        assert_eq!(
            mismatches,
            Vec::new(),
            "selectors {selectors:#x}, flags {flags:#x}"
        );
        if selectors == 1 << 22 {
            frame.assert_pixel(2, 0, IMAGE_READ_DISABLED_BLENDED_RGBA16);
        }
    }
}

#[test]
fn cross_backend_differential_hidden_coverage_blend() {
    let draw = || Tri::flat().left_major().edges(2.0, 6.0).rows(0..3);
    for low in [(1 << 22) | 0x1048, (1 << 22) | (1 << 18) | 0x4340] {
        let results: Vec<_> = (1..=8u32)
            .map(|count| {
                let setup = Rdp::new(8, 4)
                    .cpu_raster_only()
                    .cycle(CycleType::One)
                    .dither_disabled()
                    // Both combiner cycles pass Primitive. Low RGB bits must
                    // drop out when the second draw reads RGBA16 memory.
                    .combine((0x00FF_FFFF, 0xFFFD_F6DB))
                    .other_mode_low(1 << 12)
                    .prim_color(0x2747_6700 | (count * 32).min(255))
                    .triangle(draw())
                    .state(crate::wire_words::set_other_mode_bits(0, 0xf0, low))
                    .state(crate::wire_words::set_prim_color(0, 0, 0x80f0_4080))
                    .triangle(draw());
                let (_, frame, mismatches) = color_target_differential(setup);
                assert_eq!(mismatches, Vec::new(), "count={count} low={low:#x}");
                frame.pixel(2, 0) & !1
            })
            .collect();
        if low & 8 != 0 {
            // Four incoming samples wrap with five destination samples.
            assert_ne!(results[3], results[4]);
        } else {
            // Counts two and three have the same visible coverage bit.
            assert_ne!(results[1], results[2]);
        }
    }
}

#[test]
fn cross_backend_differential_copy_rgba5551_alpha_compare() {
    use fn64_render::RenderConfig;

    const W: u32 = 8;
    const H: u32 = 4;
    const CBUF: u32 = TARGET_ADDRESS;
    const TEX: u32 = 0x0400;
    const TARGET_BYTES: usize = (W * H * 2) as usize;
    const BG: u16 = 0x003f; // opaque blue background

    // 4 RGBA5551 texels: transparent black, opaque green, transparent red, opaque white.
    let texels: [u16; 4] = [0x0000, 0x07c1, 0xf800, 0xffff];
    let tex_bytes: Vec<u8> = texels.iter().flat_map(|px| px.to_be_bytes()).collect();

    let build_stream = |cycle_bits: u32, alpha_compare_low: u32, blend_color: Option<u32>| {
        let mut words = Vec::new();
        // SetScissor: 4-pixel aligned for Copy mode.
        words.extend([(0x2du32 << 24), ((W * 4) << 12) | (H * 4)]);
        // Fill mode clear of framebuffer to opaque blue (BG).
        words.extend([0x2f30_0000, 0]);
        words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), CBUF]);
        words.extend([0x37u32 << 24, (u32::from(BG) << 16) | u32::from(BG)]);
        words.extend([(0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4), 0]);
        // Load 4x1 RGBA16 texture into TMEM word 0 via tile 0.
        words.extend([(0x3du32 << 24) | (2 << 19) | 3, TEX]);
        words.extend([(0x35u32 << 24) | (2 << 19) | (1 << 9), 0]);
        words.extend([0x26u32 << 24, 0]);
        words.extend([(0x34u32 << 24), (3 * 4) << 12]);
        words.extend([(0x32u32 << 24), (3 * 4) << 12]);
        if let Some(color) = blend_color {
            words.extend([0x39u32 << 24, color]);
        }
        // 1-cycle: (G_CC_DECALRGBA, G_CC_DECALRGBA); 2-cycle: (G_CC_DECALRGBA, G_CC_PASS2).
        let combine_w1 = if cycle_bits == (1 << 20) {
            0xfffc_f238
        } else {
            0xfffc_f279
        };
        words.extend([0x3cff_ffff, combine_w1]);
        // G_TC_FILT (6 << 9) plus disabled RGB/alpha dither so 1/2-cycle compares deterministically.
        let high = cycle_bits | (6 << 9) | (3 << 6) | (3 << 4);
        // Passthrough blender for 1/2-cycle (P = Combined, M = Combined, A = 0, B = 0).
        let low = alpha_compare_low;
        words.extend([(0x2fu32 << 24) | high, low]);
        // Inclusive 4x1 in Copy (lrx=3, lry=0, dsdx=4<<10); exclusive 4x1 in 1/2-cycle (lrx=4, lry=1, dsdx=1<<10).
        let is_copy = cycle_bits == (2 << 20);
        let (lrx, lry, dsdx) = if is_copy {
            (3 * 4, 0, 4u32 << 10)
        } else {
            (4 * 4, 1 * 4, 1u32 << 10)
        };
        words.extend([
            (0x24u32 << 24) | (lrx << 12) | lry,
            0,
            0,
            (dsdx << 16) | (1 << 10),
        ]);
        words
    };

    let run_diff = |name: &str, words: &[u32]| -> [u16; 4] {
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for (i, &w) in words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        for (i, &b) in tex_bytes.iter().enumerate() {
            ref_rdram[(TEX as usize + i) ^ 3] = b;
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF, true)
            .unwrap_or_else(|e| panic!("[{name}] reference failed: {e}"));
        let expected: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF as usize + i) ^ 3])
            .collect();

        let actual = run_raw_dpc_wgpu(W, H, CBUF, TARGET_BYTES, words, &[(TEX, &tex_bytes)]);
        assert_eq!(
            actual, expected,
            "[{name}] fn64-render-wgpu diverged from fn64-render-reference"
        );
        [
            u16::from_be_bytes([actual[0], actual[1]]),
            u16::from_be_bytes([actual[2], actual[3]]),
            u16::from_be_bytes([actual[4], actual[5]]),
            u16::from_be_bytes([actual[6], actual[7]]),
        ]
    };

    // 1. Copy + AlphaCompare::Threshold with unset SetBlendColor (blend_color.a == 0):
    //    RGBA5551 texels with alpha=0 are discarded; alpha=1 texels overwrite background.
    let copy_threshold_zero = run_diff(
        "copy_rgba5551_threshold_blend_alpha_zero",
        &build_stream(2 << 20, 1, None),
    );
    assert_eq!(copy_threshold_zero, [BG, 0x07c1, BG, 0xffff]);

    // 2. Copy + AlphaCompare::Threshold with blend_color.a == 255:
    //    RGBA5551 still keys strictly on its 1-bit alpha (alpha != 0).
    let copy_threshold_max = run_diff(
        "copy_rgba5551_threshold_blend_alpha_255",
        &build_stream(2 << 20, 1, Some(0x0000_00ff)),
    );
    assert_eq!(copy_threshold_max, [BG, 0x07c1, BG, 0xffff]);

    // 3. Copy + AlphaCompare::Dither with unset SetBlendColor (blend_color.a == 0):
    //    RGBA5551 alpha bit still acts as hard write enable (no noise dependence).
    let copy_dither_zero = run_diff(
        "copy_rgba5551_dither_blend_alpha_zero",
        &build_stream(2 << 20, 3, None),
    );
    assert_eq!(copy_dither_zero, [BG, 0x07c1, BG, 0xffff]);

    // 4. Copy + AlphaCompare::None:
    //    Transparent texels are NOT discarded when alpha compare is disabled.
    let copy_none = run_diff("copy_rgba5551_none", &build_stream(2 << 20, 0, None));
    assert_eq!(copy_none, [0x0001, 0x07c1, 0xf801, 0xffff]);

    // 5. 1-cycle + AlphaCompare::Threshold + blend_color.a == 0:
    //    Normal threshold semantics: 0 >= 0 passes, so alpha=0 texels are written.
    let one_cycle_threshold_zero = run_diff(
        "one_cycle_rgba5551_threshold_blend_alpha_zero",
        &build_stream(0 << 20, 1, Some(0x0000_0000)),
    );
    assert_eq!(one_cycle_threshold_zero, [0x0001, 0x07c1, 0xf801, 0xffff]);

    // 6. 2-cycle + AlphaCompare::Threshold + blend_color.a == 0:
    //    Normal threshold semantics: 0 >= 0 passes, so alpha=0 texels are written.
    let two_cycle_threshold_zero = run_diff(
        "two_cycle_rgba5551_threshold_blend_alpha_zero",
        &build_stream(1 << 20, 1, Some(0x0000_0000)),
    );
    assert_eq!(two_cycle_threshold_zero, [0x0001, 0x07c1, 0xf801, 0xffff]);

    // 7. CI8 + RGBA16 TLUT + Copy + AlphaCompare::Threshold + blend_color.a == 0:
    //    Matches fn64-render-reference (`blend.rs:131-149`): the 1-bit alpha-key
    //    shortcut applies only to direct RGBA16 tiles, so CI8+TLUT retains the
    //    8-bit comparator (`0 >= 0 == true`) and writes alpha=0 texels.
    {
        use fn64_render_reference::{gbi, raster::Framebuffer};

        const CI_TEX: u32 = 0x0400;
        const CI_TLUT: u32 = 0x0600;
        let ci_indices: [u8; 4] = [0, 1, 2, 3];
        // TLUT entries mirror `texels`: [0x0000, 0x07c1, 0xf800, 0xffff].
        let tlut_bytes: Vec<u8> = texels.iter().flat_map(|px| px.to_be_bytes()).collect();

        // Build raw DPC stream for WgpuBackend.
        let mut wgpu_words = Vec::new();
        wgpu_words.extend([(0x2du32 << 24), ((W * 4) << 12) | (H * 4)]);
        wgpu_words.extend([0x2f30_0000, 0]);
        wgpu_words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), CBUF]);
        wgpu_words.extend([0x37u32 << 24, (u32::from(BG) << 16) | u32::from(BG)]);
        wgpu_words.extend([(0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4), 0]);
        // Load 4-entry RGBA16 TLUT into TMEM word 256 via tile 7.
        wgpu_words.extend([(0x3du32 << 24) | (2 << 19), CI_TLUT]);
        wgpu_words.extend([(0x35u32 << 24) | 256, 7 << 24]);
        wgpu_words.extend([0x26u32 << 24, 0]);
        wgpu_words.extend([0x30u32 << 24, (7 << 24) | (3 << 14)]);
        // Load 4x1 CI8 texels into TMEM word 0 via tile 0.
        wgpu_words.extend([(0x3du32 << 24) | (2 << 21) | (1 << 19) | 3, CI_TEX]);
        wgpu_words.extend([(0x35u32 << 24) | (2 << 21) | (1 << 19) | (1 << 9), 0]);
        wgpu_words.extend([0x26u32 << 24, 0]);
        wgpu_words.extend([0x34u32 << 24, (3 * 4) << 12]);
        wgpu_words.extend([0x32u32 << 24, (3 * 4) << 12]);
        // Copy (2 << 20) + G_TT_RGBA16 (2 << 14) + G_TC_FILT (6 << 9) + dither disabled,
        // AlphaCompare::Threshold (1), unset SetBlendColor (blend_color.a == 0).
        let high = (2 << 20) | (2 << 14) | (6 << 9) | (3 << 6) | (3 << 4);
        wgpu_words.extend([(0x2fu32 << 24) | high, 1]);
        wgpu_words.extend([(0x24u32 << 24) | ((3 * 4) << 12), 0, 0, (4u32 << 26) | (1 << 10)]);

        let wgpu_actual = run_raw_dpc_wgpu(
            W,
            H,
            CBUF,
            TARGET_BYTES,
            &wgpu_words,
            &[(CI_TEX, &ci_indices), (CI_TLUT, &tlut_bytes)],
        );
        let wgpu_row: [u16; 4] = [
            u16::from_be_bytes([wgpu_actual[0], wgpu_actual[1]]),
            u16::from_be_bytes([wgpu_actual[2], wgpu_actual[3]]),
            u16::from_be_bytes([wgpu_actual[4], wgpu_actual[5]]),
            u16::from_be_bytes([wgpu_actual[6], wgpu_actual[7]]),
        ];

        // Decode the same CI8 + RGBA16 TLUT + Copy texrect through fn64-render-reference's
        // GBI decoder and rasterize directly via `Framebuffer::draw_copy_texture_rectangle`
        // (`validate_copy_texture_rectangle` rejects TLUT Copy at the backend validator, while
        // `copy_alpha_compare_value` in `blend.rs:131-149` defines the rasterizer contract).
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for (i, &b) in ci_indices.iter().enumerate() {
            ref_rdram[(CI_TEX as usize + i) ^ 3] = b;
        }
        for (i, &b) in tlut_bytes.iter().enumerate() {
            ref_rdram[(CI_TLUT as usize + i) ^ 3] = b;
        }
        // Convert raw RDP opcodes (0x20..=0x3f) to GBI opcodes (0xe0..=0xff), keeping the
        // trailing 4-word TextureRectangle's S/T word untouched, and terminate with 0xdf.
        let texrect_start = wgpu_words.len() - 4;
        let mut gbi_words: Vec<u32> = wgpu_words[..texrect_start]
            .chunks_exact(2)
            .flat_map(|pair| [pair[0] | 0xc000_0000, pair[1]])
            .collect();
        gbi_words.extend([
            wgpu_words[texrect_start] | 0xc000_0000,
            wgpu_words[texrect_start + 1],
            wgpu_words[texrect_start + 2],
            wgpu_words[texrect_start + 3],
            0xdf00_0000,
            0,
        ]);
        for (i, &w) in gbi_words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        let rect = gbi::decode_raw_rdp_ops(&ref_rdram, COMMAND_START)
            .expect("reference decoder decodes CI8+TLUT Copy stream")
            .into_iter()
            .find_map(|op| match op {
                gbi::RenderOp::TextureRectangle(r) => Some(r),
                _ => None,
            })
            .expect("decoded stream contains TextureRectangle");
        let mut ref_fb = Framebuffer::new(W, H);
        ref_fb.clear(0, 0, 255, 255);
        ref_fb.draw_copy_texture_rectangle(&rect);
        let ref_row: [u16; 4] = core::array::from_fn(|x| {
            let p = &ref_fb.pixels[x * 4..x * 4 + 4];
            (u16::from(p[0] >> 3) << 11)
                | (u16::from(p[1] >> 3) << 6)
                | (u16::from(p[2] >> 3) << 1)
                | 1
        });

        assert_eq!(
            wgpu_row, ref_row,
            "[copy_ci8_rgba16_tlut_threshold_blend_alpha_zero] fn64-render-wgpu diverged from fn64-render-reference"
        );
        assert_eq!(wgpu_row, [0x0001, 0x07c1, 0xf801, 0xffff]);
    }
}

/// Cross-backend differential proving hardware-accurate `LOD_FRACTION` in
/// `TextureRectangle` color and alpha C slots across `G_TL_LOD` (`Clamp`,
/// `Sharpen`, `Detail`), `G_TL_TILE` two-cycle, flipped axes, fractional
/// steps, and negative-control refusal of one-cycle reads without `G_TL_LOD`.
#[test]
fn cross_backend_differential_texrect_lod_fraction() {
    use fn64_render::RenderConfig;

    const W: u32 = 32;
    const H: u32 = 16;
    const CBUF_ADDR: u32 = TARGET_ADDRESS;
    const TARGET_BYTES: usize = (W * H * 2) as usize;
    const TEX0_ADDR: u32 = 0x0200;
    const TEX1_ADDR: u32 = 0x0400;

    fn set_color_image(addr: u32, width: u32) -> [u32; 2] {
        [(0x3fu32 << 24) | (2 << 19) | (width - 1), addr]
    }
    fn set_fill_color(color: u32) -> [u32; 2] {
        [0x37u32 << 24, color]
    }
    fn fill_rect(ulx: u16, uly: u16, lrx: u16, lry: u16) -> [u32; 2] {
        [
            (0x36u32 << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
        ]
    }
    fn set_scissor(w: u32, h: u32) -> [u32; 2] {
        [0x2du32 << 24, ((w * 4) << 12) | (h * 4)]
    }
    fn set_env_color(rgba8: u32) -> [u32; 2] {
        [0x3bu32 << 24, rgba8]
    }
    fn set_prim_color(min_lod: u8, lod_frac: u8, rgba8: u32) -> [u32; 2] {
        [
            (0x3au32 << 24) | (u32::from(min_lod & 0x1f) << 8) | u32::from(lod_frac),
            rgba8,
        ]
    }
    fn set_blend_color(rgba8: u32) -> [u32; 2] {
        [0x39u32 << 24, rgba8]
    }
    fn pack_combine(rgb0: [u32; 4], alpha0: [u32; 4], rgb1: [u32; 4], alpha1: [u32; 4]) -> [u32; 2] {
        let w0 = (0x3cu32 << 24)
            | ((rgb0[0] & 0x0f) << 20)
            | ((rgb0[2] & 0x1f) << 15)
            | ((alpha0[0] & 0x07) << 12)
            | ((alpha0[2] & 0x07) << 9)
            | ((rgb1[0] & 0x0f) << 5)
            | (rgb1[2] & 0x1f);
        let w1 = ((rgb0[1] & 0x0f) << 28)
            | ((rgb1[1] & 0x0f) << 24)
            | ((alpha1[0] & 0x07) << 21)
            | ((alpha1[2] & 0x07) << 18)
            | ((rgb0[3] & 0x07) << 15)
            | ((alpha0[1] & 0x07) << 12)
            | ((alpha0[3] & 0x07) << 9)
            | ((rgb1[3] & 0x07) << 6)
            | ((alpha1[1] & 0x07) << 3)
            | (alpha1[3] & 0x07);
        [w0, w1]
    }
    fn set_other_modes(cycle: u32, tex_lod: bool, detail: u32, low: u32) -> [u32; 2] {
        let high = (cycle << 20)
            | ((detail & 3) << 17)
            | (u32::from(tex_lod) << 16)
            | (6 << 9)
            | (3 << 6)
            | (3 << 4);
        [(0x2fu32 << 24) | high, low]
    }
    fn load_rgba16_tile(tile: u32, tmem_word: u32, addr: u32) -> Vec<u32> {
        vec![
            (0x3du32 << 24) | (2 << 19) | 3,
            addr,
            (0x35u32 << 24) | (2 << 19) | (1 << 9) | (tmem_word & 0x1ff),
            ((tile & 7) << 24) | (2 << 18) | (2 << 8),
            0x26u32 << 24,
            0,
            0x34u32 << 24,
            ((tile & 7) << 24) | ((3 * 4) << 12),
        ]
    }
    #[allow(clippy::too_many_arguments)]
    fn texrect(
        flip: bool,
        tile: u32,
        ulx: u16,
        uly: u16,
        lrx: u16,
        lry: u16,
        dsdx: i16,
        dtdy: i16,
    ) -> [u32; 4] {
        let op = if flip { 0x25u32 } else { 0x24u32 };
        [
            (op << 24) | (u32::from(lrx & 0xfff) << 12) | u32::from(lry & 0xfff),
            ((tile & 7) << 24) | (u32::from(ulx & 0xfff) << 12) | u32::from(uly & 0xfff),
            0,
            (u32::from(dsdx as u16) << 16) | u32::from(dtdy as u16),
        ]
    }

    let tile0_tex = 0xf801u16.to_be_bytes().repeat(4); // red
    let tile1_tex = 0x003fu16.to_be_bytes().repeat(4); // blue
    let blobs = [
        (TEX0_ADDR, tile0_tex.as_slice()),
        (TEX1_ADDR, tile1_tex.as_slice()),
    ];

    let run_both = |name: &str, words: &[u32]| -> Vec<u8> {
        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for (i, &w) in words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        for &(addr, data) in &blobs {
            for (i, &b) in data.iter().enumerate() {
                ref_rdram[(addr as usize + i) ^ 3] = b;
            }
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF_ADDR, true)
            .unwrap_or_else(|e| panic!("[{name}] reference failed: {e}"));
        let expected: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF_ADDR as usize + i) ^ 3])
            .collect();

        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for &(addr, data) in &blobs {
            let start = addr as usize;
            wgpu_rdram[start..start + data.len()].copy_from_slice(data);
        }
        let request = session.plan_request(capture(words.to_vec()));
        let planned = wgpu_backend
            .plan_raw_dpc(request)
            .unwrap_or_else(|e| panic!("[{name}] wgpu plan failed: {e}"));
        let read_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound = session.finalize_and_submit(planned, read_capture).unwrap();
        let submission = bound.submission();
        let prepared = wgpu_backend
            .execute_raw_dpc(bound)
            .unwrap_or_else(|e| panic!("[{name}] wgpu execute failed: {e}"));
        let staged = wgpu_backend.staged_guest_render_target_writes(submission);
        let staged_ranges: Vec<_> = staged
            .iter()
            .map(|write| {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    panic!("[{name}] expected RDRAM staged write");
                };
                range
            })
            .collect();
        let committed = session
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let copyback = wgpu_backend.committed_guest_render_target_bytes(submission);
        for (range, bytes) in staged_ranges.iter().zip(copyback.iter()) {
            let s = range.start().get() as usize;
            let l = range.len() as usize;
            wgpu_rdram[s..s + l].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = session.seal_publication(committed, ready).unwrap();
        let _ = wgpu_backend.publish_raw_dpc(capsule);

        let wgpu_resident = wgpu_backend
            .color_targets()
            .unwrap()
            .residents()
            .iter()
            .find(|r| r.key().address().get() == CBUF_ADDR)
            .unwrap()
            .device_bytes()
            .device_bytes();
        assert_eq!(
            wgpu_resident,
            expected.as_slice(),
            "[{name}] wgpu resident bytes diverged from reference"
        );
        assert_eq!(
            &wgpu_rdram[CBUF_ADDR as usize..CBUF_ADDR as usize + TARGET_BYTES],
            expected.as_slice(),
            "[{name}] wgpu copyback bytes diverged from reference"
        );
        expected
    };

    let prologue = || -> Vec<u32> {
        let mut words = Vec::new();
        words.extend(set_scissor(W, H));
        words.extend([0x2f30_0000, 0]);
        words.extend(set_color_image(CBUF_ADDR, W));
        words.extend(set_fill_color(0x0001_0001));
        words.extend(fill_rect(0, 0, ((W - 1) * 4) as u16, ((H - 1) * 4) as u16));
        words.extend(load_rgba16_tile(0, 0, TEX0_ADDR));
        words.extend(load_rgba16_tile(1, 1, TEX1_ADDR));
        words
    };

    // 1. TwoCycle + G_TL_LOD + Clamp: trilinear (TEXEL1 - TEXEL0) * LOD_FRACTION + TEXEL0
    //    followed by cycle 1 (PRIMITIVE - ENV) * COMBINED + ENV (matches real-world OpenGL/LibDragon
    //    trilinear texrect combiner with LodFraction in BOTH color C=13 and alpha C=0).
    {
        let mut words = prologue();
        words.extend(set_prim_color(0, 0, 0xf8f8_f8ff));
        words.extend(set_env_color(0x2040_60ff));
        // c0: (TEXEL1 - TEXEL0) * LOD_FRACTION + TEXEL0 (RGB and Alpha)
        // c1: (PRIM - ENV) * COMBINED + ENV, alpha = COMBINED
        words.extend(pack_combine(
            [2, 1, 13, 1],
            [2, 1, 0, 1],
            [3, 5, 0, 5],
            [7, 7, 7, 0],
        ));
        words.extend(set_other_modes(1, true, 0, 0x0f0a_4000));
        words.extend(texrect(false, 0, 2 * 4, 2 * 4, 14 * 4, 8 * 4, 1024, 1024));
        let out = run_both("two-cycle-clamp-trilinear", &words);
        assert_ne!(&out[(2 * W as usize + 2) * 2..(2 * W as usize + 2) * 2 + 2], &0x0001u16.to_be_bytes());
    }

    // 2. Observable Color C and Alpha C LOD_FRACTION across Clamp, Detail, and Sharpen,
    //    covering OneCycle + G_TL_LOD, TwoCycle + G_TL_LOD, TwoCycle + G_TL_TILE,
    //    integer and fractional steps, min_lod, and flipped axes.
    let prim_env_lod_rgb = [3, 5, 13, 5]; // (PRIM - ENV) * LOD_FRACTION + ENV
    let prim_env_lod_a = [3, 5, 0, 5]; // (PRIM_A - ENV_A) * LOD_FRACTION + ENV_A
    let pass_combined_rgb = [15, 15, 31, 0];
    let pass_combined_a = [7, 7, 7, 0];

    for (name, cycle, tex_lod, detail, min_lod, flip, dsdx, dtdy, low) in [
        ("one-cycle-lod-clamp", 0, true, 0, 0, false, 1024, 1024, 0x0f0a_4000),
        ("two-cycle-tile-clamp", 1, false, 0, 0, false, 1024, 1024, 0x0f0a_4000),
        ("two-cycle-lod-detail-mag", 1, true, 2, 0, false, 512, 0, 0x0f0a_4000),
        ("two-cycle-lod-detail-minlod", 1, true, 2, 24, false, 256, 0, 0x0f0a_4000),
        ("two-cycle-lod-detail-mid", 1, true, 2, 0, false, 1536, 0, 0x0f0a_4000),
        ("two-cycle-lod-detail-frac-1023", 1, true, 2, 0, false, 1023, 0, 0x0f0a_4000),
        ("two-cycle-lod-detail-frac-1000-flip", 1, true, 2, 0, true, 1000, 0, 0x0f0a_4000),
        ("two-cycle-lod-sharpen-mag", 1, true, 1, 0, false, 512, 0, 0x0f0a_4000),
        ("two-cycle-lod-sharpen-minlod", 1, true, 1, 20, false, 128, 0, 0x0f0a_4000),
        ("two-cycle-lod-sharpen-frac-500", 1, true, 1, 10, false, 500, 0, 0x0f0a_4000),
        ("two-cycle-lod-sharpen-frac-500-flip", 1, true, 1, 10, true, 500, 0, 0x0f0a_4000),
        ("two-cycle-lod-sharpen-mid", 1, true, 1, 0, false, 1536, 0, 0x0f0a_4000),
        ("two-cycle-tile-detail-frac", 1, false, 2, 4, false, 500, 0, 0x0f0a_4000),
        // Alpha C LOD_FRACTION observed via threshold alpha compare (blend_alpha = 128):
        ("one-cycle-lod-alpha-c-threshold", 0, true, 2, 0, false, 1023, 0, 0x0f0a_4001),
    ] {
        let mut words = prologue();
        // Use PRIM = (80, 120, 200, 255), ENV = (200, 160, 80, 0) so even negative
        // sharpen extrapolation stays inside [0, 1] and is clearly observable.
        words.extend(set_prim_color(min_lod, 0, 0x5078_c8ff));
        words.extend(set_env_color(0xc8a0_5000));
        words.extend(set_blend_color(0x0000_0080));
        if cycle == 0 {
            words.extend(pack_combine(
                prim_env_lod_rgb,
                prim_env_lod_a,
                prim_env_lod_rgb,
                prim_env_lod_a,
            ));
        } else {
            words.extend(pack_combine(
                prim_env_lod_rgb,
                prim_env_lod_a,
                pass_combined_rgb,
                pass_combined_a,
            ));
        }
        words.extend(set_other_modes(cycle, tex_lod, detail, low));
        words.extend(texrect(flip, 0, 0, 0, (W * 4) as u16, (H * 4) as u16, dsdx, dtdy));
        run_both(name, &words);
    }

    // 3. TwoCycle + G_TL_LOD + Detail blending TEXEL0 (red) and TEXEL1 (blue)
    //    via LOD_FRACTION across fractional step 1023 (straddling 32) so both
    //    per-pixel tile switching and per-pixel lod_fraction execute together.
    {
        let mut words = prologue();
        words.extend(set_prim_color(0, 0, 0xffff_ffff));
        words.extend(pack_combine(
            [2, 1, 13, 1],
            [7, 7, 7, 6],
            pass_combined_rgb,
            pass_combined_a,
        ));
        words.extend(set_other_modes(1, true, 2, 0x0f0a_4000));
        words.extend(texrect(false, 0, 0, 0, (W * 4) as u16, (H * 4) as u16, 1023, 0));
        let out = run_both("two-cycle-detail-texel-blend-frac-1023", &words);
        // Column 0 steps 31 (< 32 -> tile0=red, tile1=blue, frac=31/32 -> mostly blue);
        // column 1 steps 32 (>= 32 -> tile0=blue, tile1=blue -> pure blue).
        assert_ne!(&out[0..2], &out[2..4]);
        assert_eq!(&out[2..4], &0x003fu16.to_be_bytes());
    }

    // 4. Negative control: OneCycle without G_TL_LOD reading observable LOD_FRACTION
    //    remains refused by name on wgpu (matching raw_triangle's paraLLEl rule).
    for (slot_name, rgb, alpha) in [
        ("color", prim_env_lod_rgb, [7, 7, 7, 3]),
        ("alpha", [15, 15, 31, 3], prim_env_lod_a),
    ] {
        let mut words = prologue();
        words.extend(set_prim_color(0, 0, 0x5078_c8ff));
        words.extend(set_env_color(0xc8a0_5000));
        words.extend(pack_combine(rgb, alpha, rgb, alpha));
        words.extend(set_other_modes(0, false, 0, 0x0f0a_4000));
        words.extend(texrect(false, 0, 0, 0, 16 * 4, 8 * 4, 1024, 1024));
        let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
        configure_extent(&mut wgpu_backend, W, H);
        let mut wgpu_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for &(addr, data) in &blobs {
            let start = addr as usize;
            wgpu_rdram[start..start + data.len()].copy_from_slice(data);
        }
        let request = session.plan_request(capture(words));
        let planned = wgpu_backend.plan_raw_dpc(request).unwrap();
        let read_capture = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let s = read.range().start().get() as usize;
                    let l = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, wgpu_rdram[s..s + l].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound = session.finalize_and_submit(planned, read_capture).unwrap();
        let err = wgpu_backend
            .execute_raw_dpc(bound)
            .expect_err("one-cycle LOD_FRACTION without G_TL_LOD must be refused")
            .to_string();
        assert!(
            err.contains("texture rectangle combiner admission") && err.contains("LodFraction"),
            "[{slot_name}] unexpected error: {err}"
        );
    }
}

#[test]
fn cross_backend_differential_alpha_compare_threshold_with_ordered_alpha_dither() {
    use fn64_render::RenderConfig;

    const W: u32 = 4;
    const H: u32 = 4;
    const CBUF: u32 = TARGET_ADDRESS;
    const TEX: u32 = 0x0400;
    const TARGET_BYTES: usize = (W * H * 2) as usize;
    const BG: u16 = 0x003f; // opaque blue
    const FG: u16 = 0xff8f; // yellow (RGB555 = 31,30,7; A=1 in FB)
    const MAGIC_SQUARE: [[u8; 4]; 4] = [[0, 6, 1, 7], [4, 2, 5, 3], [3, 5, 2, 4], [7, 1, 6, 0]];
    const BAYER: [[u8; 4]; 4] = [[0, 4, 1, 5], [4, 0, 5, 1], [3, 7, 2, 6], [7, 3, 6, 2]];

    // 1x1 RGBA32 texture: RGB = (248, 240, 56) (packs to 0xff0f with cov=1), configurable alpha.
    let run_case = |name: &str,
                    tex_alpha: u8,
                    threshold: u8,
                    rgb_dither_bits: u32,
                    alpha_dither_bits: u32,
                    alpha_cvg_sel: bool|
     -> [[bool; 4]; 4] {
        let tex_bytes = [248u8, 240, 56, tex_alpha];
        let mut words = Vec::new();
        words.extend([(0x2du32 << 24), ((W * 4) << 12) | (H * 4)]);
        words.extend([0x2f30_0000, 0]);
        words.extend([(0x3fu32 << 24) | (2 << 19) | (W - 1), CBUF]);
        words.extend([0x37u32 << 24, (u32::from(BG) << 16) | u32::from(BG)]);
        words.extend([(0x36u32 << 24) | (((W - 1) * 4) << 12) | ((H - 1) * 4), 0]);
        // Load 1x1 RGBA32 texture into TMEM word 0 via tile 0.
        words.extend([(0x3du32 << 24) | (3 << 19), TEX]);
        words.extend([(0x35u32 << 24) | (3 << 19) | (1 << 9), 0]);
        words.extend([0x26u32 << 24, 0]);
        words.extend([(0x34u32 << 24), 0]);
        words.extend([(0x32u32 << 24), 0]);
        words.extend([0x39u32 << 24, u32::from(threshold)]);
        // 1-cycle: Color = Tex0, Alpha = Tex0Alpha.
        words.extend([0x3cff_ffff, 0xfffc_f279]);
        // 1-cycle, BI_LERP_0|BI_LERP_1, requested rgb/alpha dither, ALPHA_COMPARE_EN.
        let high = (1 << 11) | (1 << 10) | (rgb_dither_bits << 6) | (alpha_dither_bits << 4);
        let low = 1u32 | if alpha_cvg_sel { 1 << 13 } else { 0 };
        words.extend([(0x2fu32 << 24) | high, low]);
        // 4x4 texrect with dsdx=0, dtdy=0 so every pixel samples the 1x1 texel.
        words.extend([(0x24u32 << 24) | ((W * 4) << 12) | (H * 4), 0, 0, 0]);

        let mut ref_rdram = vec![0u8; LAYOUT_BYTES as usize];
        for (i, &w) in words.iter().enumerate() {
            let off = COMMAND_START as usize + i * 4;
            ref_rdram[off..off + 4].copy_from_slice(&w.to_ne_bytes());
        }
        for (i, &b) in tex_bytes.iter().enumerate() {
            ref_rdram[(TEX as usize + i) ^ 3] = b;
        }
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let end = COMMAND_START + (words.len() * 4) as u32;
        ref_backend
            .process_rdp_commands(&mut ref_rdram, COMMAND_START, end, CBUF, true)
            .unwrap_or_else(|e| panic!("[{name}] reference failed: {e}"));
        let expected: Vec<u8> = (0..TARGET_BYTES)
            .map(|i| ref_rdram[(CBUF as usize + i) ^ 3])
            .collect();

        let actual = run_raw_dpc_wgpu(W, H, CBUF, TARGET_BYTES, &words, &[(TEX, &tex_bytes)]);
        assert_eq!(
            actual, expected,
            "[{name}] fn64-render-wgpu diverged from fn64-render-reference"
        );

        let mut mask = [[false; 4]; 4];
        for y in 0..4usize {
            for x in 0..4usize {
                let idx = (y * 4 + x) * 2;
                let px = u16::from_be_bytes([actual[idx], actual[idx + 1]]);
                assert!(px == BG || px == FG, "[{name}] unexpected pixel {px:#06x} at ({x},{y})");
                mask[y][x] = px == FG;
            }
        }
        mask
    };

    // MagicSquare + Pattern (RGB=0, Alpha=0): alpha=0 against thresholds 1..=8.
    for threshold in 1u8..=8 {
        let mask = run_case(
            &format!("magic_pattern_a0_th{threshold}"),
            0,
            threshold,
            0,
            0,
            false,
        );
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(
                    mask[y][x],
                    MAGIC_SQUARE[y][x] >= threshold,
                    "magic pattern a=0 th={threshold} at ({x},{y})"
                );
            }
        }
    }

    // Saturating boundary: alpha=254 against threshold=255 with MagicSquare Pattern.
    let mask_254 = run_case("magic_pattern_a254_th255", 254, 255, 0, 0, false);
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(
                mask_254[y][x],
                254u8.saturating_add(MAGIC_SQUARE[y][x]) >= 255,
                "magic pattern a=254 th=255 at ({x},{y})"
            );
        }
    }

    // RGB=Disabled(3) + Alpha=Pattern(0) substitutes Bayer; InversePattern(1) uses 7 - Bayer.
    let mask_bayer = run_case("bayer_pattern_a0_th4", 0, 4, 3, 0, false);
    let mask_inv = run_case("bayer_inv_pattern_a0_th4", 0, 4, 3, 1, false);
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(mask_bayer[y][x], BAYER[y][x] >= 4, "bayer at ({x},{y})");
            assert_eq!(mask_inv[y][x], (7 - BAYER[y][x]) >= 4, "inv bayer at ({x},{y})");
        }
    }

    // ALPHA_CVG_SEL bypasses alpha dither: full coverage alpha (255) passes threshold 255
    // everywhere even when texel alpha=0 and MagicSquare[0][0]=0.
    let mask_cvg = run_case("alpha_cvg_sel_bypasses_dither", 0, 255, 0, 0, true);
    assert_eq!(mask_cvg, [[true; 4]; 4]);
}
