use super::*;

/// The non-shaded, non-textured, non-depth triangle opcode: four base-edge
/// words, 32 bytes.
const BASE: u8 = 0x08;

/// Builds one triangle's four base-edge wire words, big-endian, exactly as
/// the RDP command stream carries them.
///
/// Delegates to the crate's shared `wire_words` builder, which owns the
/// layout; this signature is kept so the tests below read unchanged.
#[allow(clippy::too_many_arguments)]
fn wire(
    lft: bool,
    yl: i16,
    ym: i16,
    yh: i16,
    xl: i32,
    dxldy: i32,
    xh: i32,
    dxhdy: i32,
    xm: i32,
    dxmdy: i32,
) -> Vec<u8> {
    crate::wire_words::EdgeWords {
        lft,
        yl,
        ym,
        yh,
        xl,
        dxldy,
        xh,
        dxhdy,
        xm,
        dxmdy,
        ..crate::wire_words::EdgeWords::zeroed()
    }
    .bytes(BASE)
}

fn decode(bytes: &[u8]) -> RawTriangle {
    RawTriangle::decode(BASE, bytes).expect("hand-built base triangle is 32 bytes")
}

use crate::wire_words::{line, px};

// ---------------------------------------------------------------------------
// The polarity of wire bit 23
// ---------------------------------------------------------------------------

#[test]
fn the_wm2000_title_triangle_spans_run_major_left_to_minor_right() {
    // Byte-exact coefficients from WM2000's live title-scene XBUS stream,
    // as pinned by `fn64-render-reference`'s
    // `real_stream_left_major_rect_split_triangle_rasterizes_interior`
    // (`raster/tests/group2.rs:1336`). This is the ONLY ground truth in the
    // repo for wire bit 23's polarity: RT64 never decodes raw RDP edge
    // coefficients at all.
    //
    // Read the geometry independently of any span code, from the numbers:
    //   xh    =   770048 / 65536 = 11.75 px, and dxhdy == 0 -- a VERTICAL
    //                                        edge parked at x = 11.75.
    //   xm    =   701940 / 65536 = 10.71 px, dxmdy = 272435 / 65536
    //                                      = +4.157 px per scanline.
    // The H (major) edge is the constant one at 11.75; the M (minor) edge
    // starts just LEFT of it and marches RIGHT, so by scanline 15 it is far
    // to the right of the major edge. The only non-empty reading is
    // major-on-the-left. And this triangle carries bit 23 SET.
    //
    // Therefore bit 23 set == LEFT-major. The decoder's accessor
    // `RawTriangle::right_major()` names the same bit with the opposite
    // sense; `left_major()` here is where that is corrected, once.
    let triangle = decode(&wire(
        true, 106, 106, 17, 6832128, -16842729, 770048, 0, 701940, 272435,
    ));
    assert!(
        triangle.right_major(),
        "the live-stream tri carries bit 23 set"
    );
    assert!(
        left_major(&triangle),
        "bit 23 set means the H edge is on the LEFT"
    );

    // Scanline 15, sample row y*8+7 = 127 eighths.
    //   yh = 17 (S11.2) -> yh & !3 = 16 -> high_origin_eighth = 32.
    //   major_x = xh + 0 * (127-32)/8      = 770048          = 11.75 px
    //   ym = 106 -> middle_eighth = 212 > 127, so the minor edge is XM:
    //   minor_x = xm + 272435 * (127-32)/8
    //           = 701940 + floor(272435 * 95 / 8)
    //           = 701940 + floor(25881325 / 8) = 701940 + 3235165 = 3937105
    //           = 60.07 px
    let (left, right) = row_span(&triangle, 15 * 8 + 7);
    assert_eq!(left, 770048, "the major edge is the LEFT one");
    assert_eq!(right, 3_937_105, "the minor edge is the RIGHT one");
    assert!(right > left, "a left-major span is non-empty");
}

#[test]
fn inverting_bit_twenty_three_makes_the_wm2000_title_triangle_empty() {
    // The failure mode the reference recorded and this lane must never
    // reintroduce: with the polarity flipped, the SAME live-stream triangle
    // computes right < left on every scanline and rasterizes zero pixels --
    // "raw RDP geometry decoded but never rasterized a single pixel".
    //
    // Driven by clearing bit 23 on the wire rather than by calling an
    // internal with a flag, so this exercises the real decode path.
    let flipped = decode(&wire(
        false, 106, 106, 17, 6832128, -16842729, 770048, 0, 701940, 272435,
    ));
    let (left, right) = row_span(&flipped, 15 * 8 + 7);
    assert!(right < left, "the inverted reading yields an empty span");
    assert_eq!(row_pixel_range(&flipped, 15, 320), None);
    assert!(covered_rows(&flipped, 320, 240).is_empty());
}

#[test]
fn the_wm2000_title_triangle_covers_its_hand_derived_rows() {
    let triangle = decode(&wire(
        true, 106, 106, 17, 6832128, -16842729, 770048, 0, 701940, 272435,
    ));
    // Vertical extent, by hand:
    //   yh_eighth = 17*2 = 34, yl_eighth = 106*2 = 212.
    //   min_y = ceil((34-7)/8) = ceil(27/8) = 4
    //   max_y = ceil((212-1)/8) = ceil(211/8) = 27
    assert_eq!(row_range(&triangle, 240), (4, 27));

    let rows = covered_rows(&triangle, 320, 240);
    assert_eq!(rows.first().map(|row| row.y), Some(4));
    assert_eq!(rows.last().map(|row| row.y), Some(26));
    assert_eq!(rows.len(), 23);

    // Scanline 15's own range, from the two edge values derived by hand in
    // `the_wm2000_title_triangle_spans_run_major_left_to_minor_right` --
    // except that the range is the UNION over the scanline's four sample
    // rows, and the minor edge marches right, so the widest sample row (7/8)
    // sets the right end while the narrowest (1/8) sets the left.
    //   sample row 1/8: minor_x = 701940 + floor(272435*(121-32)/8)
    //                           = 701940 + floor(24246715/8)
    //                           = 701940 + 3030839 = 3732779
    //   min_left over the four rows is the constant major edge, 770048.
    //   max_right is the 7/8 row's 3937105.
    //   x0 = ceil((770048 - 7*65536/8) / 65536) = ceil((770048-57344)/65536)
    //      = ceil(712704/65536) = ceil(10.875) = 11
    //   x1 = ceil((3937105 - 65536/8) / 65536) = ceil((3937105-8192)/65536)
    //      = ceil(3928913/65536) = ceil(59.95) = 60
    assert_eq!(row_pixel_range(&triangle, 15, 320), Some((11, 60)));

    // The reference's own oracle asserts an interior pixel at (30,15) is
    // covered and (5,15) is not. Both agree with the range above, and this
    // module reproduces them through its own per-pixel coverage.
    assert_eq!(pixel_coverage(&triangle, 30, 15), 8);
    assert_eq!(pixel_coverage(&triangle, 5, 15), 0);
}

#[test]
fn row_hoisted_attribute_samples_match_the_unhoisted_edge_walk() {
    let triangle = decode(&wire(
        true, 106, 106, 17, 6832128, -16842729, 770048, 0, 701940, 272435,
    ));
    for y in 0..32 {
        let row = AttributeSampleRow::new(&triangle, y);
        for x in 0..96 {
            assert_eq!(
                row.sample(x),
                attribute_sample_unhoisted(&triangle, x, y),
                "sample mismatch at ({x}, {y})"
            );
        }
    }
}

#[test]
fn coverage_mask_population_and_first_sample_match_the_existing_oracles() {
    let triangle = decode(&wire(
        true, 106, 106, 17, 6832128, -16842729, 770048, 0, 701940, 272435,
    ));
    for y in -2..32 {
        let row = AttributeSampleRow::new(&triangle, y);
        for x in -2..96 {
            let combined = row.coverage_and_sample(x);
            assert_eq!(
                u32::from(
                    combined
                        .map(|(mask, _)| mask.coverage().count())
                        .unwrap_or(0),
                ),
                pixel_coverage(&triangle, x, y),
                "coverage mismatch at ({x}, {y})"
            );
            assert_eq!(
                combined.map(|(_, sample)| sample),
                attribute_sample_unhoisted(&triangle, x, y),
                "first-sample mismatch at ({x}, {y})"
            );
            assert_eq!(
                row.coverage_mask(x),
                combined.map(|(mask, _)| mask),
                "mask-only and combined walks differ at ({x}, {y})"
            );
        }
    }
}

#[test]
fn latched_attribute_span_step_matches_adjacent_interpolation_with_wrapping() {
    let triangle = decode(&wire(
        true, 106, 106, 17, 6832128, -16842729, 770048, 0, 701940, 272435,
    ));
    let planes = [
        AttributePlane {
            base: 0x1234_5678,
            dx: 0x0001_2345,
            de: -0x0002_3456,
            dy: 0x0003_4567,
        },
        AttributePlane {
            base: i32::MAX - 0x100,
            dx: i32::MAX,
            de: i32::MIN,
            dy: -1,
        },
        AttributePlane {
            base: i32::MIN + 0x100,
            dx: i32::MIN,
            de: i32::MAX,
            dy: 1,
        },
    ];
    for y in -2..32 {
        let row = AttributeSpanRow::new(&triangle, y);
        for plane in planes {
            for x in [-65_536, -1, 0, 1, 65_535] {
                let value = row.interpolate(plane, x);
                assert_eq!(
                    AttributeSpanRow::step(plane, value),
                    row.interpolate(plane, x.wrapping_add(1)),
                    "step mismatch at row {y}, x {x}, plane {plane:?}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Geometry, on hand-built triangles whose answer is arithmetic
// ---------------------------------------------------------------------------

#[test]
fn an_axis_aligned_left_major_box_covers_exactly_its_own_rectangle() {
    // A degenerate "triangle" whose two edges are both vertical, at x=4 and
    // x=12, spanning scanlines 2..=5. Every scanline must report [4, 12).
    //   yh = line(2) = 8, yl = line(6) = 24, ym = yl so the XL edge never
    //   takes over within the covered range... except that sample rows at or
    //   past ym use XL, and ym == yl == 24 means no sample row reaches it.
    let triangle = decode(&wire(
        true,
        line(6),
        line(6),
        line(2),
        px(12),
        0,
        px(4),
        0,
        px(12),
        0,
    ));
    // min_y = ceil((16-7)/8) = ceil(9/8) = 2; max_y = ceil((48-1)/8) = 6.
    assert_eq!(row_range(&triangle, 240), (2, 6));
    let rows = covered_rows(&triangle, 320, 240);
    assert_eq!(rows.len(), 4);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.y, 2 + index as u32);
        // x0 = ceil((4*65536 - 57344)/65536) = ceil(3.125) = 4
        // x1 = ceil((12*65536 - 8192)/65536) = ceil(11.875) = 12
        assert_eq!((row.x0, row.x1), (4, 12));
    }
    // Interior fully covered; the pixel just outside each end is not.
    assert_eq!(pixel_coverage(&triangle, 8, 3), 8);
    assert_eq!(pixel_coverage(&triangle, 3, 3), 0);
    assert_eq!(pixel_coverage(&triangle, 12, 3), 0);
    assert_eq!(pixel_coverage(&triangle, 8, 1), 0, "above YH");
    assert_eq!(pixel_coverage(&triangle, 8, 6), 0, "at or below YL");
}

#[test]
fn a_right_major_triangle_mirrors_the_span_sides() {
    // Same edges, bit 23 CLEAR: the H edge is now the RIGHT side, so the
    // span runs minor(12) -> major(4) and is empty. Pins that `left_major`
    // is actually consulted rather than the sides being fixed.
    let triangle = decode(&wire(
        false,
        line(6),
        line(6),
        line(2),
        px(12),
        0,
        px(4),
        0,
        px(12),
        0,
    ));
    let (left, right) = row_span(&triangle, 3 * 8 + 1);
    assert_eq!((left, right), (px(12) as i64, px(4) as i64));
    assert!(covered_rows(&triangle, 320, 240).is_empty());
}

#[test]
fn a_sloped_minor_edge_widens_each_declared_row_by_its_own_slope() {
    // Major edge parked at x=4; minor edge starts at x=4 and marches right
    // one whole pixel per scanline. Scanline n's right end must therefore
    // grow by exactly one pixel per scanline -- the property a single
    // collapsed span would destroy.
    let triangle = decode(&wire(
        true,
        line(10),
        line(10),
        line(0),
        px(4),
        0,
        px(4),
        0,
        px(4),
        px(1),
    ));
    let rows = covered_rows(&triangle, 320, 240);
    assert_eq!(rows.len(), 10);
    for row in &rows {
        assert_eq!(row.x0, 4);
    }
    // Row y's widest sample row is y*8+7 eighths; high_origin is 0.
    //   minor_x = 4*65536 + 65536 * (8y+7) / 8 = 65536 * (4 + y + 7/8)
    //   x1 = ceil((minor_x - 8192)/65536) = ceil(4 + y + 0.875 - 0.125)
    //      = ceil(4 + y + 0.75) = 5 + y
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.x1, 5 + index as u32, "row {} right end", row.y);
    }
}

#[test]
fn the_minor_edge_switches_from_xm_to_xl_at_ym() {
    // XM runs from x=4 rightward; at YM=scanline 4 the minor edge jumps to
    // XL at x=20 and stays. A sample row below YM must read XL, not XM.
    let triangle = decode(&wire(
        true,
        line(8),
        line(4),
        line(0),
        px(20),
        0,
        px(0),
        0,
        px(4),
        0,
    ));
    // Sample row in scanline 1 (below YM=32 eighths): minor is XM = 4 px.
    assert_eq!(row_span(&triangle, 1 * 8 + 1).1, i64::from(px(4)));
    // Sample row in scanline 5 (at/past YM): minor is XL = 20 px.
    assert_eq!(row_span(&triangle, 5 * 8 + 1).1, i64::from(px(20)));
    let rows = covered_rows(&triangle, 320, 240);
    assert_eq!(rows[0].x1, 4);
    assert_eq!(rows[5].x1, 20);
}

#[test]
fn covered_rows_clamps_to_the_target_and_drops_rows_it_leaves_empty() {
    // A triangle whose vertical extent runs off the bottom of a 4-row
    // target and whose horizontal extent runs off the right of a 6-column
    // one. Nothing outside the target may be declared.
    let triangle = decode(&wire(
        true,
        line(100),
        line(100),
        line(0),
        px(50),
        0,
        px(2),
        0,
        px(50),
        0,
    ));
    let rows = covered_rows(&triangle, 6, 4);
    assert_eq!(rows.len(), 4);
    for row in &rows {
        assert!(row.y < 4);
        assert_eq!((row.x0, row.x1), (2, 6));
    }
    // A triangle entirely to the right of a narrow target declares nothing
    // rather than an empty or clamped-to-zero-width row.
    let rows = covered_rows(&triangle, 2, 4);
    assert!(rows.is_empty());
}

#[test]
fn a_zero_height_triangle_declares_no_rows() {
    let triangle = decode(&wire(
        true,
        line(3),
        line(3),
        line(3),
        px(12),
        0,
        px(4),
        0,
        px(12),
        0,
    ));
    assert!(covered_rows(&triangle, 320, 240).is_empty());
}

#[test]
fn a_partially_covered_edge_pixel_reports_partial_coverage() {
    // Left edge parked at x = 4.5 (halfway through pixel 4): of pixel 4's
    // two sample columns (x+1/8 = 4.125 and x+5/8 = 4.625) only the second
    // is inside, so four of eight subsamples are covered. Pixel 5 is fully
    // inside. This is the fact that makes a declared row a SUPERSET of the
    // drawn pixels, which `raster_flat_triangle` must handle.
    let triangle = decode(&wire(
        true,
        line(4),
        line(4),
        line(0),
        px(12),
        0,
        px(4) + (1 << 15),
        0,
        px(12),
        0,
    ));
    assert_eq!(pixel_coverage(&triangle, 4, 1), 4);
    assert_eq!(pixel_coverage(&triangle, 5, 1), 8);
    // The declared range still starts at pixel 4, because the pixel is
    // partly covered: x0 = ceil((4.5*65536 - 57344)/65536) = ceil(3.625) = 4.
    assert_eq!(row_pixel_range(&triangle, 1, 320), Some((4, 12)));
}

// ---------------------------------------------------------------------------
// The fixed-point helpers, on the cases `/` gets wrong
// ---------------------------------------------------------------------------

#[test]
fn fixed_mul_ratio_floors_toward_negative_infinity() {
    // A negative slope walked one subpixel: truncation would give -1, but
    // the RDP's edge walk floors, so this must be -2.
    assert_eq!(fixed_mul_ratio(-9, 1, 8), -2);
    assert_eq!(fixed_mul_ratio(9, 1, 8), 1);
    // The full i32 range times a large subpixel delta stays in i64.
    assert_eq!(fixed_mul_ratio(i32::MIN, 8, 8), i64::from(i32::MIN));
}

#[test]
fn ceil_ratio_rounds_up_on_both_sides_of_zero() {
    assert_eq!(ceil_ratio(9, 8), 2);
    assert_eq!(ceil_ratio(8, 8), 1);
    assert_eq!(ceil_ratio(-9, 8), -1);
    assert_eq!(ceil_ratio(-8, 8), -1);
    assert_eq!(ceil_ratio(-1, 8), 0);
}

// ---------------------------------------------------------------------------
// The coverage samples are a CHECKERBOARD, not a 2x4 grid
// ---------------------------------------------------------------------------

/// **The X sample columns alternate by Y row, and the difference decides
/// whether a pixel is painted at all.**
///
/// This test exists because the mutant that freezes the columns at (1, 5) on
/// every row SURVIVED the whole suite. The gradient tests above sample at Y
/// row 1, where both readings agree, so nothing reached the difference.
///
/// Hand-derived. Left edge parked at x = 0.75 px (49152 in Q16.16), right
/// edge far away. Pixel 0's eight subsamples, by
/// `crate::coverage::COVERAGE_SAMPLES`:
///   Y row 1 -> X columns 1/8 = 0.125, 5/8 = 0.625  -- both < 0.75, OUT
///   Y row 3 -> X columns 3/8 = 0.375, 7/8 = 0.875  -- 0.875 >= 0.75, IN
///   Y row 5 -> X columns 1/8, 5/8                  -- both OUT
///   Y row 7 -> X columns 3/8, 7/8                  -- 0.875 IN
/// So the checkerboard covers exactly 2 of 8.
///
/// Frozen at (1, 5) on every row, all eight samples are 0.125 or 0.625 and
/// the pixel covers ZERO -- so the pixel would not be painted at all, not
/// merely painted with a different weight.
#[test]
fn the_x_sample_columns_alternate_by_row_and_change_whether_a_pixel_is_covered() {
    // yh = 0, yl = 4 scanlines, left edge x = 0.75, right edge x = 6.
    let triangle = decode(&wire(
        true,
        line(4),
        line(4),
        0,
        px(6),
        0,
        49152,
        0,
        px(6),
        0,
    ));
    assert_eq!(
        pixel_coverage(&triangle, 0, 0),
        2,
        "pixel 0 is covered only on the Y rows whose X columns are (3, 7)"
    );
    // Pixel 1 is entirely right of the edge and fully covered either way,
    // so this test cannot pass by the coverage function returning 0.
    assert_eq!(pixel_coverage(&triangle, 1, 0), 8);

    // And the columns themselves, read off `crate::coverage::COVERAGE_SAMPLES`.
    assert_eq!(sample_x_eighths(1), [1, 5]);
    assert_eq!(sample_x_eighths(3), [3, 7]);
    assert_eq!(sample_x_eighths(5), [1, 5]);
    assert_eq!(sample_x_eighths(7), [3, 7]);
}

/// The attribute sample point follows the same checkerboard.
///
/// For the triangle above, pixel 0's FIRST covered subsample in the RDP's
/// scan order is Y row 3, X column 7/8 -- not Y row 1. So the attribute
/// plane is evaluated at `edge_delta_y_eighth = 3` and
/// `edge_delta_x = 0.875 - 0.75 = 0.125 px`, not at row 1 at all.
///
/// With the columns frozen at (1, 5) there is no covered subsample and the
/// function returns `None`, which the executor turns into a named refusal.
#[test]
fn the_attribute_sample_point_follows_the_checkerboard_too() {
    let triangle = decode(&wire(
        true,
        line(4),
        line(4),
        0,
        px(6),
        0,
        49152,
        0,
        px(6),
        0,
    ));
    let (delta_y_eighth, delta_x) =
        attribute_sample(&triangle, 0, 0).expect("pixel 0 has two covered subsamples");
    assert_eq!(delta_y_eighth, 3, "the first covered Y row is 3/8, not 1/8");
    // 7/8 px = 57344; major edge = 49152. 57344 - 49152 = 8192 = 0.125 px.
    assert_eq!(delta_x, 8192);
}

// ---------------------------------------------------------------------------
// Coefficient block decode: the split integer/fraction layout
// ---------------------------------------------------------------------------

/// Builds one 8-word coefficient block from four (integer, fraction) byte
/// pairs, each carrying four Q16.16 components.
///
/// Written from the WIRE layout, independently of the decoder: the block is
/// 64 bytes = 16 u32 halves, half `n` is byte `4n`, and each component's
/// high 16 bits go at the integer offset while its low 16 bits go at the
/// fraction offset sixteen bytes later.
fn coefficient_block(
    value: [i32; 4],
    dx: [i32; 4],
    de: [i32; 4],
    dy: [i32; 4],
) -> super::super::triangle::CoefficientWords {
    let halves = crate::wire_words::coefficient_halves(value, dx, de, dy);

    // Round-tripped through the REAL decoder rather than by constructing
    // `RawWord` directly (whose fields are private, and rightly so): a
    // shaded triangle carries exactly this block after its four base-edge
    // words, so `RawTriangle::decode` hands back the same `CoefficientWords`
    // the stream would produce.
    let mut bytes = crate::wire_words::EdgeWords {
        lft: true,
        yl: 12,
        ym: 12,
        ..crate::wire_words::EdgeWords::zeroed()
    }
    .bytes(crate::wire_words::RAW_TRIANGLE_SHADE);
    for half in halves {
        bytes.extend_from_slice(&half.to_be_bytes());
    }
    *RawTriangle::decode(crate::wire_words::RAW_TRIANGLE_SHADE, &bytes)
        .expect("a shaded triangle is 32 + 64 bytes")
        .shade()
        .expect("opcode 0x0c carries a shade block")
}

#[test]
fn shade_planes_pair_each_components_integer_with_its_own_fraction() {
    // Four distinct Q16.16 values whose integer AND fraction halves are all
    // different, so pairing any component's integer with another's fraction
    // is visible.
    let value = [0x0001_1111, 0x0002_2222, 0x0003_3333, 0x0004_4444];
    let dx = [0x0011_00aa, 0x0012_00bb, 0x0013_00cc, 0x0014_00dd];
    let de = [0x0021_0101, 0x0022_0202, 0x0023_0303, 0x0024_0404];
    let dy = [0x0031_1001, 0x0032_2002, 0x0033_3003, 0x0034_4004];
    let planes = shade_planes(&coefficient_block(value, dx, de, dy));
    for component in 0..4 {
        assert_eq!(planes[component].base, value[component], "base {component}");
        assert_eq!(planes[component].dx, dx[component], "dx {component}");
        assert_eq!(planes[component].de, de[component], "de {component}");
        assert_eq!(planes[component].dy, dy[component], "dy {component}");
    }
}

#[test]
fn texture_planes_read_s_t_and_w_from_the_same_layout() {
    // The texture block carries only three components; the fourth slot of
    // each pair is unused. Filling it with a distinctive value proves the
    // decode does not read it into S, T or W.
    let value = [0x0005_5555, 0x0006_6666, 0x0007_7777, 0x7fff_ffffu32 as i32];
    let dx = [0x0015_00ee, 0x0016_00ff, 0x0017_0011, 0x7fff_ffffu32 as i32];
    let de = [0x0025_0505, 0x0026_0606, 0x0027_0707, 0x7fff_ffffu32 as i32];
    let dy = [0x0035_5005, 0x0036_6006, 0x0037_7007, 0x7fff_ffffu32 as i32];
    let planes = texture_planes(&coefficient_block(value, dx, de, dy));
    assert_eq!(planes.len(), 3, "S, T and W only");
    for component in 0..3 {
        assert_eq!(planes[component].base, value[component], "base {component}");
        assert_eq!(planes[component].dx, dx[component], "dx {component}");
        assert_eq!(planes[component].de, de[component], "de {component}");
        assert_eq!(planes[component].dy, dy[component], "dy {component}");
    }
}

#[test]
fn stepping_a_plane_across_a_continued_run_matches_the_full_formula() {
    // The incremental texture/shade run in `raw_triangle.rs` steps each S/T/W
    // (and shade) plane by `attribute_plane_step` on a continued run instead
    // of re-evaluating `attribute_plane`. That is only sound if, holding the
    // Y subsample fixed and advancing the X delta by exactly `Q16_ONE`, the
    // single-add step reproduces the full i128-multiply-and-`div_euclid`
    // formula bit-for-bit. This test walks a run pixel-by-pixel and asserts
    // the two agree at every step, over slopes and deltas of BOTH signs --
    // the identity the optimization stands on. A step that added the wrong
    // amount (e.g. `plane.de` instead of `plane.dx`, or stepped from x=0
    // instead of the run's start) diverges here.
    let slopes: [i32; 6] = [0, 1, -1, 0x0001_2345, -0x0007_edcb, i16::MAX as i32];
    let starts: [i64; 5] = [
        0,
        3 * super::Q16_ONE + 12345,
        -(5 * super::Q16_ONE) - 999,
        super::Q16_ONE / 2,
        -(super::Q16_ONE / 3),
    ];
    for &dx in &slopes {
        let plane = AttributePlane {
            base: 0x0004_2000,
            dx,
            de: 0x0011_3300, // must NOT be what the step adds
            dy: -0x0002_1100,
        };
        for &start_x in &starts {
            for delta_y_eighth in [-24_i32, -1, 0, 7, 40] {
                // Run start: both paths use the full formula.
                let mut stepped = attribute_plane(plane, delta_y_eighth, start_x);
                assert_eq!(
                    stepped,
                    attribute_plane(plane, delta_y_eighth, start_x),
                    "run-start disagreement dx={dx} start_x={start_x} y={delta_y_eighth}",
                );
                // Advance the run: each pixel adds exactly Q16_ONE to the X
                // delta with the Y subsample unchanged -- the continued-run
                // condition the caller enforces.
                for pixel in 1..=16_i64 {
                    let delta_x = start_x + pixel * super::Q16_ONE;
                    stepped = attribute_plane_step(plane, stepped);
                    let full = attribute_plane(plane, delta_y_eighth, delta_x);
                    assert_eq!(
                        stepped, full,
                        "step diverged at pixel {pixel} dx={dx} start_x={start_x} y={delta_y_eighth}",
                    );
                }
            }
        }
    }
}

#[test]
fn a_negative_coefficient_sign_extends_from_its_integer_half_only() {
    // The integer half is signed and the fraction half is NOT: a value of
    // -1.5 is integer 0xFFFE with fraction 0x8000, and reassembling it must
    // give 0xFFFE_8000 -- not 0xFFFF_8000, which sign-extending the whole
    // 32 bits would produce.
    let negative = 0xFFFE_8000u32 as i32;
    let planes = shade_planes(&coefficient_block(
        [negative, 0, 0, 0],
        [0; 4],
        [0; 4],
        [0; 4],
    ));
    assert_eq!(planes[0].base, negative);
    assert_eq!(planes[0].base >> 16, -2, "the integer part is -2");
    assert_eq!(
        planes[0].base as u32 & 0xffff,
        0x8000,
        "the fraction is 0.5"
    );
}

/// The perspective texture-coordinate scale, pinned against RT64's
/// `tcdiv_persp` rather than against fn64's own constant.
///
/// **Expectations derived by hand from the cycle-accurate oracle, and NOT
/// from the code under test.** The reference chain, traced through three
/// files:
///
/// 1. `tcdiv_persp` (`src/core/n64video/rdp/tcoord.c:1027-1101`) is fed
///    `s >> 16`, `t >> 16`, `w >> 16` -- the INTEGER parts of the Q16.16
///    attribute planes (`rasterizer.c:689-691`). Building its
///    `tcdiv_table` exactly from `norm_point_table`/`norm_slope_table`
///    (`tcoord.c:3-24`, construction at `:1127-1146`) and evaluating it
///    gives, with the two overflow flag bits masked off:
///
///    | ss | sw | ss/sw | out | out/(ss/sw) |
///    |---|---|---|---|---|
///    | 64 | 64 | 1.0000 | 32768 | 32768.0 |
///    | 31 | 16 | 1.9375 | 63488 | 32768.0 |
///    | 300 | 100 | 3.0000 | 98306 | 32768.7 |
///
///    So `tcdiv_persp` returns `(ss/sw) * 2^15`.
///
/// 2. `tcshift_cycle` (`tcoord.c:83-102`) takes `SIGN16` of that -- the low
///    sixteen bits, signed.
///
/// 3. `texture_pipeline_cycle` reads `sfrac = sss1 & 0x1f` (`tex.c:182`):
///    five fractional bits, i.e. the field is S10.5.
///
/// Therefore the RAW S10.5 coordinate the RDP addresses with is
/// `(S/W) * 2^15`, which is `(S/W) * 2^10` **texels**. This function returns
/// the RAW value, so its scale is `2^15 = 32768`.
///
/// **Why this test did not exist and the bug shipped.** The constant was
/// fitted empirically against WM2000's title screen (see
/// `texture_coordinates_s10_5`'s own doc), where going from 1 to 1024 fixed
/// a total collapse onto texel (0,0) and left a 32x residue that reads as
/// mild mis-scaling on one large flat quad. In-match geometry is 100%
/// perspective with small polygons, where the same residue collapses each
/// triangle onto a single texel: measured at 72% of triangles requesting
/// zero whole texels of span, and 87% sampling exactly one distinct texel.
///
/// **Mutation note.** The fixture uses `S/W = 2` rather than `S/W = 1`
/// deliberately: at 1 the correct answer 32768 saturates the `i16` return to
/// 32767 under BOTH the right scale and several wrong ones, so a
/// unit-ratio fixture cannot distinguish them. A ratio of 2 with a
/// half-magnitude S keeps the expected value inside `i16` while still
/// depending on the full scale.
#[test]
fn the_perspective_scale_matches_rt64s_texel_scale() {
    // Q16.16 planes. S/W = 0.25, so the expected RAW S10.5 value is
    // 0.25 * 32768 = 8192, comfortably inside i16 and 32x away from the
    // 256 the old 1024 scale would produce.
    let s = 1_i64 << 16;
    let w = 4_i64 << 16;
    let (out_s, out_t) = super::texture_coordinates_s10_5([s, s, w], true);

    assert_eq!(
        out_s, 8192,
        "S/W = 0.25 must give 0.25 * 2^15 raw S10.5 units, matching RT64's \
         tcdiv_persp scale of 2^15"
    );
    assert_eq!(out_t, 8192, "T takes the identical path");

    // The texel coordinate that raw value denotes: 8192 / 2^5 = 256 texels,
    // which is 0.25 * 2^10 -- RT64's own `* 1024.0f` texel scale.
    assert_eq!(out_s >> 5, 256);
}

/// A second ratio, so the test pins a SCALE rather than one point.
///
/// A single fixture is satisfied by any function passing through that one
/// point -- including `s * constant` for the wrong constant paired with a
/// compensating offset. Two ratios in a fixed proportion pin the slope.
#[test]
fn the_perspective_scale_is_linear_in_the_ratio() {
    let quarter = super::texture_coordinates_s10_5([1 << 16, 1 << 16, 4 << 16], true).0;
    let eighth = super::texture_coordinates_s10_5([1 << 16, 1 << 16, 8 << 16], true).0;
    assert_eq!(quarter, 8192);
    assert_eq!(eighth, 4096);
    assert_eq!(
        quarter,
        eighth * 2,
        "halving the ratio must halve the coordinate"
    );
}

/// Isolation timing: the per-pixel COST of the three texture planes computed
/// the two ways -- full `attribute_plane` (i128 mul + div_euclid) vs stepped
/// `attribute_plane_step` (one add) -- over a long run. `#[ignore]`; run with
/// `--ignored --nocapture`. This is the THEORETICAL CEILING of the Task 6
/// optimization: the whole-raster win cannot exceed this per-pixel delta.
#[test]
#[ignore = "timing microbenchmark; run with --ignored --nocapture"]
fn texture_plane_step_vs_full_isolation() {
    let planes = [
        AttributePlane {
            base: 0x0004_2000,
            dx: 0x0001_2345,
            de: 0x0011_3300,
            dy: -0x0002_1100,
        },
        AttributePlane {
            base: -0x0003_1000,
            dx: -0x0000_edcb,
            de: 0x0004_0000,
            dy: 0x0001_0000,
        },
        AttributePlane {
            base: 1 << 20,
            dx: 0x0000_0080,
            de: 0,
            dy: 0,
        },
    ];
    let run_len: i64 = 300; // pixels per run
    let runs: u64 = 400_000; // enough runs for a stable mean

    // FULL: recompute attribute_plane every pixel.
    let start = std::time::Instant::now();
    let mut acc_full: i64 = 0;
    for r in 0..runs {
        let start_x = (r as i64 % 7) * super::Q16_ONE;
        let dy = (r % 5) as i32;
        for pixel in 0..run_len {
            let delta_x = start_x + pixel * super::Q16_ONE;
            for p in &planes {
                acc_full = acc_full.wrapping_add(attribute_plane(*p, dy, delta_x));
            }
        }
    }
    let full_ns = start.elapsed().as_nanos();
    std::hint::black_box(acc_full);

    // STEP: full on run-start, add thereafter.
    let start = std::time::Instant::now();
    let mut acc_step: i64 = 0;
    for r in 0..runs {
        let start_x = (r as i64 % 7) * super::Q16_ONE;
        let dy = (r % 5) as i32;
        let mut vals = [0i64; 3];
        for pixel in 0..run_len {
            let delta_x = start_x + pixel * super::Q16_ONE;
            for (i, p) in planes.iter().enumerate() {
                vals[i] = if pixel == 0 {
                    attribute_plane(*p, dy, delta_x)
                } else {
                    attribute_plane_step(*p, vals[i])
                };
                acc_step = acc_step.wrapping_add(vals[i]);
            }
        }
    }
    let step_ns = start.elapsed().as_nanos();
    std::hint::black_box(acc_step);

    let total_pixels = (runs * run_len as u64) as f64;
    println!(
        "[plane-iso] pixels={total_pixels:.0} full_ns={full_ns} step_ns={step_ns} \
         full_ns_per_px={:.4} step_ns_per_px={:.4} delta_ns_per_px={:.4}",
        full_ns as f64 / total_pixels,
        step_ns as f64 / total_pixels,
        (full_ns as f64 - step_ns as f64) / total_pixels,
    );
    assert_eq!(acc_full, acc_step, "the two paths must agree bit-for-bit");
}

#[test]
fn depth_span_interpolation_clamps_near_far_plane_without_i32_wrap() {
    use super::{AttributePlane, AttributeSpanRow};
    use crate::raw_dpc::triangle::RawTriangle;

    // Left-major box triangle covering x in [2, 10), y in [0, 4).
    let words: [u32; 12] = [
        (0x09 << 24) | (1 << 23) | (4 << 2),
        (4 << 18) | 0,
        10 << 16,
        0,
        2 << 16,
        0,
        10 << 16,
        0,
        0x7fff_0000,
        0x0200_0000,
        0,
        0,
    ];
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_be_bytes());
    }
    let triangle = RawTriangle::decode(0x09, &bytes).expect("valid depth triangle");
    let row = AttributeSpanRow::new(&triangle, 0);
    let plane = AttributePlane {
        base: 0x7fff_0000u32 as i32,
        dx: 0x0200_0000,
        de: 0,
        dy: 0,
    };

    // Stepping past i32::MAX must stay positive in i64 and clamp to 0x3ffff (far),
    // never wrapping negative into working_z = 0 (nearest).
    let mut val = row.interpolate_depth(plane, 2);
    for col in 2..10 {
        let interp = row.interpolate_depth(plane, col);
        assert_eq!(
            val, interp,
            "step_depth must match interpolate_depth at x={col}"
        );
        let wz = AttributeSpanRow::depth_working_z(plane, val, 0);
        let expected = if col == 2 { 0x3fff8 } else { 0x3ffff };
        assert_eq!(
            wz, expected,
            "near-far-plane Z at x={col} must stay at {expected:#x}, never wrap to 0"
        );
        val = AttributeSpanRow::step_depth(plane, val);
    }

    // Negative Z clamps to 0.
    let neg_plane = AttributePlane {
        base: -0x0100_0000,
        dx: -0x0010_0000,
        de: 0,
        dy: 0,
    };
    let neg_val = row.interpolate_depth(neg_plane, 4);
    assert_eq!(AttributeSpanRow::depth_working_z(neg_plane, neg_val, 0), 0);

    // Mid-range Z matches reference 15.3 working Z formula exactly:
    // base = 0x2000.0, dx = +0x0400.0 => at x=5 (delta=3): z = 0x2c00 -> working_z = 0x16000.
    let mid_plane = AttributePlane {
        base: 0x2000 << 16,
        dx: 0x0400 << 16,
        de: 0,
        dy: 0,
    };
    let mid_val = row.interpolate_depth(mid_plane, 5);
    assert_eq!(
        AttributeSpanRow::depth_working_z(mid_plane, mid_val, 0),
        0x16000
    );
}

#[test]
fn raw_triangle_scissor_preserves_exact_checkerboard_samples() {
    // Two sloped edges. Compare all four fractional phases on each side
    // against a direct point-in-rectangle test at each checkerboard sample.
    let tri = decode(&wire(true, 16, 16, 0, 0, 0, px(1), px(1) / 2, px(5), px(1) / 2));
    for mode in 0..4 {
        for phases in 0..256u16 {
            let left = 8 + (phases & 3);
            let top = (phases >> 2) & 3;
            let right = 20 + ((phases >> 4) & 3);
            let bottom = 12 + (phases >> 6);
            let rect = RdpScissorRect::from_wire_quarter_pixels(mode, left, top, right, bottom);
            let rows = scissored_rows(&tri, 8, 4, Some(rect));
            for y in 0..4 {
                let row = rows.iter().find(|row| row.y == y);
                let samples = row.map(|row| row.samples(&tri));
                for x in 0..8 {
                    let mut expected = 0;
                    for (bit, (dx, dy)) in COVERAGE_SAMPLES.into_iter().enumerate() {
                        let sx = 8 * x + dx;
                        let sy = 8 * y as i32 + dy;
                        if (mode < 2 || y % 2 == u32::from(mode & 1))
                            && (i32::from(left) * 2..i32::from(right) * 2).contains(&sx)
                            && (i32::from(top) * 2..i32::from(bottom) * 2).contains(&sy)
                            && (16 + sy..80 + sy).contains(&(2 * sx))
                        {
                            expected |= 1 << bit;
                        }
                    }
                    let actual = samples.as_ref().and_then(|s| s.coverage_mask(x));
                    assert_eq!(actual.map_or(0, |m| m.0), expected, "{rect:?} at ({x}, {y})");
                    assert_eq!(row.is_some_and(|r| (r.x0..r.x1).contains(&(x as u32))), expected != 0);
                    let full = samples.as_ref().and_then(|s| s.full_coverage_span());
                    assert_eq!(full.is_some_and(|(a, b)| (a..b).contains(&x)), expected == 0xff);
                }
            }
        }
    }
}
