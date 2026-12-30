//! `compute_lod_2cycle` and `perspective_divide` against values derived by
//! hand from paraLLEl-RDP's `texture.h` and `perspective.h`, never captured
//! from a run of this port.

use super::*;

fn tile(index: u8) -> TileIndex {
    TileIndex::try_new(index).unwrap()
}

fn level(max: u8) -> MaxLevel {
    MaxLevel::try_new(max).unwrap()
}

fn min_lod(value: u8) -> MinLod {
    MinLod::try_new(value).unwrap()
}

const LOD_CLAMP: TextureLodMode = TextureLodMode::new(LodTileSelection::Lod, TextureDetail::Clamp);

/// An S-only gradient: the X neighbour is `delta` away, the Y neighbour is
/// the pixel itself.
fn s_gradient(delta: i32) -> LodTexelCoordinates {
    LodTexelCoordinates::in_range([100, 7], [100 + delta, 7], [100, 7])
}

fn selection(tile0: u8, tile1: u8, fraction: i16) -> LodSelection {
    LodSelection {
        tile0: tile(tile0),
        tile1: tile(tile1),
        fraction: LodFraction(fraction),
    }
}

#[test]
fn texrect_lod_pair_uses_zero_max_level_and_signed_s10_5_steps() {
    let select = |detail: u32, ds, dt, prim| {
        TexrectLod::try_new(
            OtherMode::from_wire((1 << 16) | (detail << 17), 0),
            PrimLod::from_wire(prim),
        )
        .map(|lod| lod.offsets(ds, dt))
    };
    for prim in [0, 0x1f80, 0x1fff] {
        for (ds, dt) in [(0, 0), (31, -32), (32, 0), (0, -33), (512, 128)] {
            assert_eq!(select(0, ds, dt, prim).unwrap(), [0, 0]);
            assert_eq!(select(1, ds, dt, prim).unwrap(), [0, 0]);
        }
        assert_eq!(select(2, 31, -32, prim).unwrap(), [0, 1]);
        assert_eq!(select(2, 32, 0, prim).unwrap(), [1, 1]);
        assert_eq!(select(2, 0, -33, prim).unwrap(), [1, 1]);
    }
    assert!(matches!(
        select(3, 0, 0, 0),
        Err(TexrectExecutionError::ReservedTextureDetail)
    ));
}

#[test]
fn magnification_under_clamp_keeps_the_base_tile_and_a_zero_fraction() {
    // max_d = 16 < 32: magnify, distant = (max_level == 0) = false, so
    // lod_frac = 0 and `!sharpen && magnify` pins tile1 to tile0.
    assert_eq!(
        compute_lod(tile(2), level(3), min_lod(0), s_gradient(16), LOD_CLAMP),
        selection(2, 2, 0)
    );
}

#[test]
fn magnification_with_no_mip_chain_is_distant() {
    // max_level == 0 makes the magnified pixel distant: lod_frac = 0xff.
    assert_eq!(
        compute_lod(tile(2), level(0), min_lod(0), s_gradient(16), LOD_CLAMP),
        selection(2, 2, 0xff)
    );
}

#[test]
fn mid_level_fraction_is_max_d_times_eight_shifted_by_mip_base() {
    // max_d = 48: mip_base = findMSB(1) = 0, lod_frac = (48 << 3) & 0xff = 0x80.
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(0), s_gradient(48), LOD_CLAMP),
        selection(0, 1, 0x80)
    );
    // max_d = 96: mip_base = findMSB(3) = 1, lod_frac = (768 >> 1) & 0xff = 0x80.
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(0), s_gradient(96), LOD_CLAMP),
        selection(1, 2, 0x80)
    );
    // max_d = 64 is exactly level 1: mip_base = 1, lod_frac = (512 >> 1) & 0xff = 0.
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(0), s_gradient(64), LOD_CLAMP),
        selection(1, 2, 0)
    );
}

#[test]
fn a_t_gradient_and_a_y_neighbour_count_toward_max_d() {
    let t_only = LodTexelCoordinates::in_range([0, 0], [0, 0], [0, 48]);
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(0), t_only, LOD_CLAMP),
        selection(0, 1, 0x80)
    );
}

#[test]
fn a_negative_delta_is_one_less_than_its_magnitude() {
    // -48 ^ (-48 >> 31) = 47: lod_frac = (47 << 3) & 0xff = 0x78.
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(0), s_gradient(-48), LOD_CLAMP),
        selection(0, 1, 0x78)
    );
}

#[test]
fn mip_base_at_or_past_max_level_is_distant() {
    // max_d = 128: mip_base = findMSB(4) = 2 >= max_level 2. Clamp mode:
    // lod_frac = 0xff, tile_offset = max_level, tile1 = tile0.
    assert_eq!(
        compute_lod(tile(1), level(2), min_lod(0), s_gradient(128), LOD_CLAMP),
        selection(3, 3, 0xff)
    );
}

#[test]
fn max_d_of_0x4000_or_more_is_distant() {
    assert_eq!(
        compute_lod(tile(0), level(5), min_lod(0), s_gradient(0x4000), LOD_CLAMP),
        selection(5, 5, 0xff)
    );
    // One below the threshold takes the mip_base path instead:
    // findMSB(0x3fff >> 5) = 8 >= 5, distant as well, same result.
    assert_eq!(
        compute_lod(tile(0), level(5), min_lod(0), s_gradient(0x3fff), LOD_CLAMP),
        selection(5, 5, 0xff)
    );
}

#[test]
fn perspective_overflow_is_distant() {
    assert_eq!(
        compute_lod(
            tile(0),
            level(4),
            min_lod(0),
            LodTexelCoordinates::overflowed(),
            LOD_CLAMP
        ),
        selection(4, 4, 0xff)
    );
}

#[test]
fn tile_mode_computes_the_fraction_but_keeps_the_fixed_pair() {
    let tile_mode = TextureLodMode::new(LodTileSelection::Tile, TextureDetail::Clamp);
    assert_eq!(
        compute_lod(tile(7), level(3), min_lod(0), s_gradient(96), tile_mode),
        selection(7, 0, 0x80)
    );
}

#[test]
fn tile_selection_wraps_within_eight_slots() {
    assert_eq!(
        compute_lod(tile(6), level(3), min_lod(0), s_gradient(96), LOD_CLAMP),
        selection(7, 0, 0x80)
    );
}

#[test]
fn min_lod_clamps_the_magnified_fraction_only_under_sharpen_or_detail() {
    // max_d = 4, min_lod = 20: max(20, 4) << 3 = 160.
    let detail = TextureLodMode::new(LodTileSelection::Lod, TextureDetail::Detail);
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(20), s_gradient(4), detail),
        // Detail, magnify: tile1 = base + 0 + 1, tile0 = base + 0.
        selection(0, 1, 160)
    );
    let sharpen = TextureLodMode::new(LodTileSelection::Lod, TextureDetail::Sharpen);
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(20), s_gradient(4), sharpen),
        // Sharpen subtracts 0x100; sharpen magnification keeps tile0 + 1.
        selection(0, 1, 160 - 0x100)
    );
    // Below min_lod's reach the delta wins: max(2, 4) << 3 = 32.
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(2), s_gradient(4), detail),
        selection(0, 1, 32)
    );
    // Clamp mode never reads min_lod.
    assert_eq!(
        compute_lod(tile(0), level(3), min_lod(31), s_gradient(4), LOD_CLAMP),
        compute_lod(tile(0), level(3), min_lod(0), s_gradient(4), LOD_CLAMP)
    );
}

#[test]
fn detail_mid_level_shifts_both_tiles_up_one() {
    let detail = TextureLodMode::new(LodTileSelection::Lod, TextureDetail::Detail);
    // max_d = 96: tile_offset = 1, tile1 = base + 1 + 2, tile0 = base + 1 + 1.
    assert_eq!(
        compute_lod(tile(0), level(4), min_lod(0), s_gradient(96), detail),
        selection(2, 3, 0x80)
    );
}

const LOD_SHARPEN: TextureLodMode =
    TextureLodMode::new(LodTileSelection::Lod, TextureDetail::Sharpen);
const LOD_DETAIL: TextureLodMode =
    TextureLodMode::new(LodTileSelection::Lod, TextureDetail::Detail);

#[test]
fn sharpen_magnification_extrapolates_with_a_negative_fraction() {
    // max_d = 16 < 32, max_level 2: not distant. Sharpen: lod_frac =
    // (max(0, 16) << 3) - 0x100 = -128; `!detail`, and `!sharpen && magnify`
    // is false, so tile1 = tile0 + 1.
    assert_eq!(
        compute_lod(tile(0), level(2), min_lod(0), s_gradient(16), LOD_SHARPEN),
        selection(0, 1, -128)
    );
    // The floor of the range: max_d = 0, min_lod = 0 gives -0x100.
    assert_eq!(
        compute_lod(tile(0), level(2), min_lod(0), s_gradient(0), LOD_SHARPEN),
        selection(0, 1, -0x100)
    );
}

#[test]
fn sharpen_above_magnification_matches_clamp() {
    // max_d = 48 is a mid-level pixel; sharpen changes only the magnify arm.
    assert_eq!(
        compute_lod(tile(0), level(2), min_lod(0), s_gradient(48), LOD_SHARPEN),
        compute_lod(tile(0), level(2), min_lod(0), s_gradient(48), LOD_CLAMP)
    );
}

#[test]
fn sharpen_or_detail_keeps_the_mid_level_fraction_when_distant() {
    // max_d = 128, max_level 2: mip_base = findMSB(4) = 2 >= 2, distant.
    // Clamp forces 0xff; sharpen/detail keep ((128 << 3) >> 2) & 0xff = 0.
    assert_eq!(
        compute_lod(tile(0), level(2), min_lod(0), s_gradient(128), LOD_CLAMP),
        selection(2, 2, 0xff)
    );
    // Sharpen, distant: tile_offset = max_level, tile1 = tile0.
    assert_eq!(
        compute_lod(tile(0), level(2), min_lod(0), s_gradient(128), LOD_SHARPEN),
        selection(2, 2, 0)
    );
    // Detail, distant: tile1 = base + 2 + 1, tile0 = base + 2 + 1.
    assert_eq!(
        compute_lod(tile(0), level(2), min_lod(0), s_gradient(128), LOD_DETAIL),
        selection(3, 3, 0)
    );
}

#[test]
fn detail_magnification_pairs_the_base_tile_with_the_next() {
    // max_d = 16: detail, magnify: lod_frac = max(0, 16) << 3 = 128,
    // tile1 = base + 0 + 1, tile0 = base + 0.
    assert_eq!(
        compute_lod(tile(5), level(2), min_lod(0), s_gradient(16), LOD_DETAIL),
        selection(5, 6, 128)
    );
}

#[test]
fn detail_beyond_max_d_0x4000_reaches_one_past_max_level() {
    // max_d >= 0x4000: distant, lod_frac 0xff, tile_offset = max_level = 2;
    // detail: tile1 = tile0 = base + 2 + 1.
    assert_eq!(
        compute_lod(
            tile(0),
            level(2),
            min_lod(0),
            s_gradient(0x4000),
            LOD_DETAIL
        ),
        selection(3, 3, 0xff)
    );
}

#[test]
fn the_combiner_reads_the_fraction_over_256() {
    assert_eq!(LodFraction(0x80).combiner_input(), 0.5);
    assert_eq!(LodFraction(0xff).combiner_input(), 255.0 / 256.0);
    assert_eq!(LodFraction(0).combiner_input(), 0.0);
    // Sharpen's negative fraction keeps its sign (nine-bit signed multiplier).
    assert_eq!(LodFraction(-128).combiner_input(), -0.5);
    assert_eq!(LodFraction(-0x100).combiner_input(), -1.0);
}

#[test]
fn perspective_divide_matches_the_lut_at_exact_powers_of_two() {
    let mut overflow = PerspectiveOverflow::InRange;
    // w = 0x4000: findMSB = 14, shift 0, normout 0, rcp = 0x4000;
    // (100 * 0x4000) >> 13 = 200.
    assert_eq!(
        perspective_divide([100, -3, 0x4000], &mut overflow),
        [200, -6]
    );
    // w = 0x1000: shift 2, rcp 0x4000, >> 11: S * 8.
    assert_eq!(perspective_divide([24, 0, 0x1000], &mut overflow), [192, 0]);
    // w = 0x7fff: shift 0, normout 0x3fff, table[63] = (0x2041, -260),
    // rcp = ((-260 * 0xff) >> 10) + 0x2041 = -65 + 0x2041 = 0x2000.
    assert_eq!(
        perspective_divide([100, 0, 0x7fff], &mut overflow),
        [100, 0]
    );
    assert_eq!(overflow, PerspectiveOverflow::InRange);
}

#[test]
fn perspective_divide_flags_a_non_positive_w() {
    let mut overflow = PerspectiveOverflow::InRange;
    assert_eq!(
        perspective_divide([5, 5, 0], &mut overflow),
        [0x7fff, 0x7fff]
    );
    assert_eq!(overflow, PerspectiveOverflow::Overflowed);
}

#[test]
fn perspective_divide_saturates_an_out_of_range_product() {
    let mut overflow = PerspectiveOverflow::InRange;
    // w = 1: shift 14, rcp 0x4000, temp_mask = 0x3fff_ffff & -(1 << 15).
    // 0x4000 * 0x4000 = 1 << 28 sets bits the mask keeps: positive overflow.
    assert_eq!(
        perspective_divide([0x4000, 0, 1], &mut overflow),
        [0x7fff, 0]
    );
    assert_eq!(overflow, PerspectiveOverflow::Overflowed);
}

#[test]
fn the_x_neighbour_follows_the_span_walk_direction() {
    let plane = |base: i32, dx: i32, dy: i32| triangle_span::AttributePlane {
        base,
        dx,
        de: 0,
        dy,
    };
    // S plane steps 3.5 per pixel: the `& !0x1f` mask leaves it intact.
    let planes = [plane(0, 0x0003_8000, 0), plane(0, 0, 0), plane(0, 0, 0)];
    let stw = [10 << 16, 0, 0];
    let rightward = lod_texel_coordinates(stw, &planes, SpanStep::Rightward, TexelDivide::Affine);
    let leftward = lod_texel_coordinates(stw, &planes, SpanStep::Leftward, TexelDivide::Affine);
    assert_eq!(rightward.st_dx, [13, 0]);
    assert_eq!(leftward.st_dx, [6, 0]);
    // The Y neighbour masks its step with `& !0x7fff`: 0x0001_7fff -> 0x0001_0000.
    let planes = [plane(0, 0, 0x0001_7fff), plane(0, 0, 0), plane(0, 0, 0)];
    let coordinates = lod_texel_coordinates(stw, &planes, SpanStep::Rightward, TexelDivide::Affine);
    assert_eq!(coordinates.st_dy, [11, 0]);
}

#[test]
fn texrect_lod_select_and_invariant_selection_match_compute_lod() {
    let make = |tex_lod: bool, detail: u32, min_lod: u8| {
        TexrectLod::try_new(
            OtherMode::from_wire((u32::from(tex_lod) << 16) | (detail << 17), 0),
            PrimLod::from_wire(u32::from(min_lod) << 8),
        )
        .unwrap()
    };

    // Clamp at level zero is always distant (0xff), even under fractional steps.
    let clamp_lod = make(true, 0, 12);
    assert_eq!(
        clamp_lod.invariant_selection(1023, 500, 32, 32, true),
        (Some([0, 0]), Some(LodFraction(0xff)))
    );
    let clamp_tile = make(false, 0, 0);
    assert_eq!(
        clamp_tile.invariant_selection(1023, 500, 32, 32, true),
        (Some([0, 1]), Some(LodFraction(0xff)))
    );

    // Sharpen keeps tile offsets [0, 0] under G_TL_LOD, produces negative
    // fraction under magnification, and varies fraction under fractional steps.
    let sharpen = make(true, 1, 10);
    assert_eq!(sharpen.select(16, 0), ([0, 0], LodFraction((16 << 3) - 256)));
    assert_eq!(sharpen.select(4, 0), ([0, 0], LodFraction((10 << 3) - 256)));
    assert_eq!(sharpen.select(48, 0), ([0, 0], LodFraction(0x80)));
    assert_eq!(
        sharpen.invariant_selection(512, 0, 32, 32, true),
        (Some([0, 0]), Some(LodFraction(-128)))
    );
    assert_eq!(
        sharpen.invariant_selection(500, 0, 32, 32, true),
        (Some([0, 0]), None)
    );
    assert_eq!(
        sharpen.invariant_selection(500, 0, 32, 32, false),
        (Some([0, 0]), Some(LodFraction((15 << 3) - 256)))
    );

    // Detail switches tiles across the magnification boundary and varies
    // fraction across fractional steps even when offsets stay fixed.
    let detail = make(true, 2, 8);
    assert_eq!(detail.select(16, 0), ([0, 1], LodFraction(16 << 3)));
    assert_eq!(detail.select(4, 0), ([0, 1], LodFraction(8 << 3)));
    assert_eq!(detail.select(48, 0), ([1, 1], LodFraction(0x80)));
    assert_eq!(
        detail.invariant_selection(1023, 0, 32, 32, true),
        (None, None)
    );
    assert_eq!(
        detail.invariant_selection(1500, 0, 32, 32, true),
        (Some([1, 1]), None)
    );
}
