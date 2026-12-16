use fn64_render_ir::PhysicalMemoryLayout;

use super::*;
use crate::state::OtherMode;
use crate::targets::{ColorTargetExtent, ColorTargetKey, ColorTargetRegistry, TargetGeneration};

const RDRAM_BYTES: u32 = 8 * 1024 * 1024;
const FIXTURE_START: u32 = 0x400;

fn layout() -> PhysicalMemoryLayout {
    PhysicalMemoryLayout::try_new(RDRAM_BYTES).unwrap()
}

fn key_at(start: u32, width: u32, height: u32, format: ColorTargetFormat) -> ColorTargetKey {
    let layout = layout();
    ColorTargetKey::try_new(
        layout.address(start).unwrap(),
        ColorTargetExtent::try_new(width, height).unwrap(),
        format,
    )
    .unwrap()
}

/// `high` selects cycle type via bits 20:21 -- `3` (`0x300000`) is Fill,
/// matching `state.rs`'s `cycle_type()` `_ => CycleType::Fill` arm. `low = 0`
/// leaves every bypass-hazard bit (0x10/0x20/0x40) clear.
fn fill_cycle_other_mode() -> OtherMode {
    OtherMode::from_wire(0x0030_0000, 0)
}

fn one_cycle_other_mode() -> OtherMode {
    OtherMode::from_wire(0, 0)
}

fn rect(ulx: u16, uly: u16, lrx: u16, lry: u16) -> crate::FillRectangle {
    crate::FillRectangle::from_wire_fields(ulx, uly, lrx, lry)
}

// --- Tier 3: hand-computed unit fixtures for the 5-bit expansion + coverage ---

#[test]
fn rgba16_pixel_decode_matches_hand_worked_expansion() {
    // fill_color's high halfword covers even x, low halfword covers odd x
    // (draw.rs:152-158: rect.fill_color >> 16 for indices 0/2, as-is for
    // 1/3, i.e. even/odd by x parity).
    // Halfword 0xF801: R=11111 G=00000 B=00000 A=1
    //   R: (0b11111<<3)|(0b11111>>2) = 0xF8|0x07 = 0xFF
    //   G/B: 0
    //   A: bit0 set -> 255
    let fill_color = FillColor::from_wire(0xF801_0000 | 0xF801);
    let even = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba16, 0);
    assert_eq!(even, Rgba8::new(0xFF, 0x00, 0x00, 255));
    let odd = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba16, 1);
    assert_eq!(odd, Rgba8::new(0xFF, 0x00, 0x00, 255));
}

#[test]
fn rgba16_pixel_decode_alpha_bit_clear_is_zero_alpha() {
    // Halfword 0x0000: all zero, alpha bit clear -> alpha 0, not 255.
    let fill_color = FillColor::from_wire(0);
    let pixel = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba16, 0);
    assert_eq!(pixel, Rgba8::new(0, 0, 0, 0));
}

#[test]
fn rgba16_pixel_decode_even_and_odd_use_distinct_halfwords() {
    // High halfword all-1s green, low halfword all-1s blue -- prove x parity
    // selects the correct 16 bits, matching draw.rs:152-158 exactly (not
    // just "some halfword").
    // Halfword G: 0b0_00000_11111_0_0000 = 0x03E0 -> green channel bits 6..10 set
    //   G expand: 0b11111 -> 0xFF; R/B: 0; A: bit0=0 -> 0
    // Halfword B: 0b0_00000_00000_11111_0 -> wait, blue is bits 1..5.
    let green_halfword: u16 = 0x07C0; // R=0 G=0x1f B=0 A=0 (G is bits 6..10)
    let blue_halfword: u16 = 0x003E; // R=0 G=0 B=0x1f A=0 (B is bits 1..5)
    let fill_color =
        FillColor::from_wire((u32::from(green_halfword) << 16) | u32::from(blue_halfword));
    let even = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba16, 0);
    assert_eq!(even, Rgba8::new(0, 0xFF, 0, 0));
    let odd = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba16, 1);
    assert_eq!(odd, Rgba8::new(0, 0, 0xFF, 0));
    // x parity, not x itself, selects the halfword.
    let far_even = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba16, 40);
    assert_eq!(far_even, even);
    let far_odd = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba16, 41);
    assert_eq!(far_odd, odd);
}

#[test]
fn rgba32_pixel_decode_matches_hand_worked_coverage_unpack() {
    // draw.rs:184-188: [R,G,B,alpha_coverage] = fill_color.to_be_bytes();
    // alpha = expand_five(alpha_coverage & 0x1f) -- coverage bits (>>5)
    // are not part of the decoded pixel color at all (period 1, no
    // coverage-byte tracking in this executor's scope).
    // alpha_coverage = 0b111_11111 = 0xFF -> low5 = 0x1F -> expand -> 0xFF
    let fill_color = FillColor::from_wire(u32::from_be_bytes([0x11, 0x22, 0x33, 0xFF]));
    let pixel = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba32, 0);
    assert_eq!(pixel, Rgba8::new(0x11, 0x22, 0x33, 0xFF));

    // alpha_coverage = 0b010_00001 = 0x21 -> low5 = 0x01 -> expand ->
    // (1<<3)|(1>>2) = 8|0 = 8
    let fill_color2 = FillColor::from_wire(u32::from_be_bytes([0x00, 0x00, 0x00, 0x21]));
    let pixel2 = decode_fill_cycle_pixel(fill_color2, ColorTargetFormat::Rgba32, 0);
    assert_eq!(pixel2, Rgba8::new(0, 0, 0, 8));

    // period 1: x has no effect on RGBA32.
    let pixel_far = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba32, 99);
    assert_eq!(pixel_far, pixel);
}

// --- Tier 1: exhaustive differential against an inline-duplicated oracle ---

/// Independently re-derived oracle for `draw_fill_rectangle`'s fill-cycle
/// branch (`fn64-render-reference/src/raster/draw.rs:131-190`), written
/// without calling `decode_fill_cycle_pixel` -- a genuinely separate
/// computation path so this differential can catch a bug in either.
fn oracle_decode_16(halfword: u16) -> Rgba8 {
    let expand = |value: u16| -> u8 {
        let value = value as u8;
        (value << 3) | (value >> 2)
    };
    Rgba8::new(
        expand((halfword >> 11) & 0x1f),
        expand((halfword >> 6) & 0x1f),
        expand((halfword >> 1) & 0x1f),
        if halfword & 1 != 0 { 255 } else { 0 },
    )
}

fn oracle_decode_32(fill_color: u32) -> Rgba8 {
    let [red, green, blue, alpha_coverage] = fill_color.to_be_bytes();
    let alpha = (alpha_coverage & 0x1f) << 3 | (alpha_coverage & 0x1f) >> 2;
    Rgba8::new(red, green, blue, alpha)
}

#[test]
fn rgba16_pixel_decode_matches_oracle_exhaustively() {
    for high in 0..=u16::MAX {
        for low in [0u16, 1, 0x8000, 0xFFFF, high.wrapping_add(1)] {
            let fill_color = FillColor::from_wire((u32::from(high) << 16) | u32::from(low));
            for x in 0..4u32 {
                let expected = oracle_decode_16(if x % 2 == 0 { high } else { low });
                let actual = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba16, x);
                assert_eq!(actual, expected, "high={high:#06x} low={low:#06x} x={x}");
            }
        }
    }
}

#[test]
fn rgba32_pixel_decode_matches_oracle_exhaustively_over_alpha_coverage_byte() {
    for alpha_coverage in 0..=u8::MAX {
        let fill_color_raw = u32::from_be_bytes([0x12, 0x34, 0x56, alpha_coverage]);
        let fill_color = FillColor::from_wire(fill_color_raw);
        let expected = oracle_decode_32(fill_color_raw);
        let actual = decode_fill_cycle_pixel(fill_color, ColorTargetFormat::Rgba32, 0);
        assert_eq!(actual, expected, "alpha_coverage={alpha_coverage:#04x}");
    }
}

// --- Coordinate resolution ---

#[test]
fn whole_pixel_coordinates_resolve_by_dividing_by_four() {
    let rect = resolve_fill_pixel_rectangle(0, 0, 40, 8).expect_visible("valid rect");
    assert_eq!((rect.x0(), rect.y0(), rect.x1(), rect.y1()), (0, 0, 10, 2));
    assert_eq!(rect.width(), 11);
    assert_eq!(rect.height(), 3);
}

#[test]
fn single_pixel_rectangle_is_the_literal_edge_case() {
    let rect = resolve_fill_pixel_rectangle(0, 0, 0, 0).expect_visible("1x1 rect");
    assert_eq!(rect.width(), 1);
    assert_eq!(rect.height(), 1);
}

#[test]
fn fractional_edge_rounds_matching_reference() {
    // ulx=1 (0.25) -> ceil=1, uly=0 -> 0, lrx=40 (10.0) -> floor=10, lry=8 (2.0) -> floor=2
    let rect = resolve_fill_pixel_rectangle(1, 0, 40, 8).expect_visible("fractional rect");
    assert_eq!((rect.x0(), rect.y0(), rect.x1(), rect.y1()), (1, 0, 10, 2));
}

#[test]
fn inverted_rectangle_clips_empty() {
    assert_eq!(
        resolve_fill_pixel_rectangle(40, 0, 4, 8),
        crate::targets::PrimitiveClip::Empty
    );
}

#[test]
fn fill_target_extent_matches_reference_with_a_larger_scissor() {
    use fn64_render_reference::{gbi, raster::Framebuffer};

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 237;
    const COLOR: u32 = 0xf801_003e;
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, WIDTH, HEIGHT, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let scissor = RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 324 * 4, 244 * 4);

    for y0 in [0, HEIGHT] {
        let mut reference = Framebuffer::new(WIDTH, HEIGHT);
        reference.clear(0, 255, 0, 255);
        let seed = [0x07, 0xc1].repeat((WIDTH * HEIGHT) as usize);
        reference.draw_fill_rectangle(
            &gbi::FillRectangle {
                ulx: 0.0,
                uly: y0 as f32,
                lrx: 321.0,
                lry: 239.0,
                fill_color: COLOR,
                cycle_type: gbi::CycleType::Fill,
                scissor: Some(gbi::ScissorRect {
                    ulx: 0.0,
                    uly: 0.0,
                    lrx: 324.0,
                    lry: 244.0,
                    field: false,
                    keep_odd: false,
                }),
                other_mode: gbi::OtherMode::default(),
                combiner: gbi::CombinerState::default(),
                blender: gbi::BlenderState::default(),
            },
            gbi::ColorImage {
                format: 0,
                size: 2,
                width: WIDTH as u16,
                address: FIXTURE_START,
            },
        );
        let expected = reference
            .pixels
            .chunks_exact(4)
            .flat_map(|rgba| {
                let packed = (u16::from(rgba[0] >> 3) << 11)
                    | (u16::from(rgba[1] >> 3) << 6)
                    | (u16::from(rgba[2] >> 3) << 1)
                    | u16::from(rgba[3] != 0);
                packed.to_be_bytes()
            })
            .collect::<Vec<_>>();

        let mut resident = Some(seed.clone());
        let mut coverage = Some(super::super::ColorCoverageState::unknown(key.extent()));
        let draw = execute_fill_rectangle_owned(
            &candidate,
            fill_cycle_other_mode(),
            FillColor::from_wire(COLOR),
            rect(0, (y0 * 4) as u16, 321 * 4, 239 * 4),
            scissor,
            &mut resident,
            &mut coverage,
        )
        .unwrap();
        if y0 == HEIGHT {
            assert_eq!(draw, super::super::PrimitiveClip::Empty);
            assert_eq!(resident.unwrap(), expected);
            assert_eq!(expected, seed);
            assert!(coverage.is_some());
        } else {
            let draw = draw.expect_visible("the first 237 rows survive");
            assert_eq!(
                draw.rectangle(),
                TargetRectangle::try_new(0, 0, WIDTH, HEIGHT).unwrap()
            );
            assert_eq!(draw.device_bytes().device_bytes(), expected);
            assert!(draw
                .coverage()
                .cells()
                .chunks_exact(2)
                .all(|pair| pair == [8, 1]));
        }
    }
}

#[test]
fn zero_height_degenerate_rectangle_via_equal_y_is_one_row_inclusive() {
    let rect = resolve_fill_pixel_rectangle(40, 40, 40, 40).expect_visible("1x1 rect");
    assert_eq!(rect.width(), 1);
    assert_eq!(rect.height(), 1);
}

// --- Tier 2 + characterization: real executor against a real target ---

fn other_mode_with_hazard(bit: u32) -> OtherMode {
    OtherMode::from_wire(0x0030_0000, bit)
}

#[test]
fn non_fill_cycle_is_rejected_before_touching_the_target() {
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let error = execute_fill_rectangle(
        &candidate,
        one_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(0, 0, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap_err();
    assert!(matches!(error, FillExecutionError::NotFillCycle));
}

#[test]
fn z_cmp_bypass_hazard_is_rejected_before_touching_the_target() {
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let error = execute_fill_rectangle(
        &candidate,
        other_mode_with_hazard(0x0010),
        FillColor::from_wire(0xF801_F801),
        rect(0, 0, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        FillExecutionError::UnsafeFillCycleBypass {
            hazards: FillCycleBypassHazards {
                depth_compare: true,
                ..
            }
        }
    ));
}

#[test]
fn z_upd_and_im_rd_bypass_hazards_are_each_rejected() {
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    for (bit, expect_update, expect_read) in [(0x0020, true, false), (0x0040, false, true)] {
        let error = execute_fill_rectangle(
            &candidate,
            other_mode_with_hazard(bit),
            FillColor::from_wire(0xF801_F801),
            rect(0, 0, 12, 4),
            crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
            None,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            FillExecutionError::UnsafeFillCycleBypass {
                hazards: FillCycleBypassHazards { depth_update, image_read, .. }
            } if depth_update == expect_update && image_read == expect_read
        ));
    }
}

#[test]
fn full_extent_new_target_writes_exact_bytes() {
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    // Fill cycle bypasses the pixel pipeline: the memory interface expands
    // each 16-bit fill-register halfword to an 18-bit framebuffer pixel by
    // replicating its LSB into the hidden coverage bits (Programming Manual
    // §12.8.2). Bit 0 clear therefore remains clear in visible RGBA16, so
    // this deliberately differs from the one-/two-cycle coverage packers.
    let fill_color = FillColor::from_wire(0xF800_F800);
    let completed = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        fill_color,
        rect(0, 0, 12, 4), // (12>>2)=3 -> x1=3, width 4; (4>>2)=1 -> y1=1, height 2
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap().expect_visible("fill visible");
    assert_eq!(completed.rectangle().width(), 4);
    assert_eq!(completed.rectangle().height(), 2);
    let bytes = completed.device_bytes().device_bytes();
    assert_eq!(bytes, [0xF8, 0x00].repeat(8));

    let initialized = candidate.admit_completed_initialization(completed).unwrap();
    assert_eq!(initialized.initialized_region().rows(), 2);
}

#[test]
fn owned_fill_reuses_the_complete_target_allocation() {
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let resident = vec![0x5a; 16];
    let allocation = resident.as_ptr();
    let mut resident_slot = Some(resident);
    let completed = execute_fill_rectangle_owned(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(0, 0, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        &mut resident_slot,
        &mut None,
    )
    .unwrap()
    .expect_visible("fill visible");

    assert_eq!(completed.device_bytes().device_bytes().as_ptr(), allocation);
    assert_eq!(
        completed.device_bytes().device_bytes(),
        [0xF8, 0x01].repeat(8)
    );
}

#[test]
fn resident_sub_rectangle_write_patches_only_the_claimed_rows_exact_bytes() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);

    // Seed a resident 4x2 target, all red (0xF801 per pixel).
    let candidate = registry.begin_candidate(key).unwrap();
    let seed = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(0, 0, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap().expect_visible("fill visible");
    let initialized = candidate.admit_completed_initialization(seed).unwrap();
    registry.commit_initialized(initialized).unwrap();
    assert_eq!(
        registry.residents()[0].generation(),
        TargetGeneration::FIRST
    );
    let resident_bytes_before = registry.residents()[0]
        .device_bytes()
        .device_bytes()
        .to_vec();
    assert_eq!(resident_bytes_before, [0xF8, 0x01].repeat(8));

    // Sub-rectangle write: only row 1 (y in [1,1]), all green
    // (halfword 0x07C1: G=31, A=1 -> expand G=0xFF, repack -> 0x07C1).
    let candidate2 = registry.begin_candidate(key).unwrap();
    assert_eq!(candidate2.predecessor(), Some(TargetGeneration::FIRST));
    let completed = execute_fill_rectangle(
        &candidate2,
        fill_cycle_other_mode(),
        FillColor::from_wire(0x07C1_07C1),
        rect(0, 4, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff), // uly raw 4 -> y0=1; lry raw 4 -> y1=1 (single row)
        Some(&resident_bytes_before),
    )
    .unwrap().expect_visible("fill visible");
    assert_eq!(completed.rectangle().y(), 1);
    assert_eq!(completed.rectangle().height(), 1);
    let patched = completed.device_bytes().device_bytes();
    // Row 0 unchanged (still red), row 1 patched to green.
    assert_eq!(&patched[0..8], [0xF8, 0x01].repeat(4).as_slice());
    assert_eq!(&patched[8..16], [0x07, 0xC1].repeat(4).as_slice());

    let initialized2 = candidate2
        .admit_completed_initialization(completed)
        .unwrap();
    let resident = registry.commit_initialized(initialized2).unwrap();
    assert_eq!(resident.generation(), TargetGeneration(2));
    assert_eq!(
        resident.device_bytes().device_bytes(),
        [
            [0xF8, 0x01].repeat(4).as_slice(),
            [0x07, 0xC1].repeat(4).as_slice(),
        ]
        .concat()
    );
}

#[test]
fn resident_candidate_without_resident_bytes_is_rejected_not_zero_filled() {
    // A resident candidate (predecessor.is_some()) with no resident_bytes
    // supplied must be rejected, not silently treated as a fresh
    // (zero-filled) target -- that would discard every row outside the
    // claimed rectangle, a silent data-loss shrug rather than a loud trap.
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let seed = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(0, 0, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap().expect_visible("fill visible");
    let initialized = candidate.admit_completed_initialization(seed).unwrap();
    registry.commit_initialized(initialized).unwrap();
    let resident_bytes_before = registry.residents()[0]
        .device_bytes()
        .device_bytes()
        .to_vec();

    let candidate2 = registry.begin_candidate(key).unwrap();
    assert!(candidate2.predecessor().is_some());
    let error = execute_fill_rectangle(
        &candidate2,
        fill_cycle_other_mode(),
        FillColor::from_wire(0x07C1_07C1),
        rect(0, 4, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        FillExecutionError::MissingResidentBytes { key: rejected_key } if rejected_key == key
    ));
    // Nonmutation: the resident target is untouched.
    assert_eq!(
        registry.residents()[0].generation(),
        TargetGeneration::FIRST
    );
    assert_eq!(
        registry.residents()[0].device_bytes().device_bytes(),
        resident_bytes_before.as_slice()
    );
}

#[test]
fn fill_target_extent_clips_a_staged_write_without_touching_the_resident() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let seed = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(0, 0, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap().expect_visible("fill visible");
    let initialized = candidate.admit_completed_initialization(seed).unwrap();
    registry.commit_initialized(initialized).unwrap();
    let before = registry.residents()[0]
        .device_bytes()
        .device_bytes()
        .to_vec();

    let candidate2 = registry.begin_candidate(key).unwrap();
    let draw = execute_fill_rectangle(
        &candidate2,
        fill_cycle_other_mode(),
        FillColor::from_wire(0x0000_0000),
        rect(0, 0, 20, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        Some(&before),
    )
    .unwrap()
    .expect_visible("columns 0 through 3 survive the target clip");
    assert_eq!(
        draw.rectangle(),
        TargetRectangle::try_new(0, 0, 4, 2).unwrap()
    );
    assert_eq!(draw.device_bytes().device_bytes(), &[0; 16]);
    // The resident retains its prior bytes until the candidate is published.
    assert_eq!(
        registry.residents()[0].generation(),
        TargetGeneration::FIRST
    );
    assert_eq!(
        registry.residents()[0].device_bytes().device_bytes(),
        before.as_slice()
    );
}

#[test]
fn resident_byte_length_mismatch_is_rejected_without_touching_the_target() {
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let wrong_length_bytes = vec![0u8; 4]; // target needs 8*2=16 bytes
    let error = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(0, 0, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        Some(&wrong_length_bytes),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        FillExecutionError::Target(TargetError::CompletedByteLengthMismatch {
            expected: 16,
            actual: 4,
            ..
        })
    ));
}

#[test]
fn rgba32_target_format_stride_is_four_bytes_per_pixel() {
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba32);
    let candidate = registry.begin_candidate(key).unwrap();
    let fill_color = FillColor::from_wire(u32::from_be_bytes([0x10, 0x20, 0x30, 0xFF]));
    let completed = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        fill_color,
        rect(0, 0, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap().expect_visible("fill visible");
    let bytes = completed.device_bytes().device_bytes();
    assert_eq!(bytes.len(), 32); // 8 pixels * 4 bytes
    assert_eq!(&bytes[0..4], [0x10, 0x20, 0x30, 0xFF]);
    assert_eq!(&bytes[28..32], [0x10, 0x20, 0x30, 0xFF]);
}

#[test]
fn a_partial_fill_of_a_brand_new_target_refuses_without_seed_bytes() {
    // **Retargeted, not deleted.** This used to assert
    // `PartialNewTargetInitialization`: that a brand-new target could not
    // become resident from a partial rectangle at all. That refusal was
    // wrong -- hardware's untouched pixels are simply the RDRAM bytes that
    // were already there, and refusing swallowed every partial-rect fill,
    // which is ordinary content.
    //
    // What was RIGHT about it, and what this now pins, is the narrower
    // fact: the untouched pixels must not be fabricated. A partial fill
    // with no seed still refuses, by name, and still publishes nothing.
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    assert_eq!(candidate.predecessor(), None);
    let error = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(0, 4, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff), // partial: only row 1
        None,
    )
    .unwrap_err();
    assert!(
        matches!(error, FillExecutionError::MissingSeedBytes { .. }),
        "expected MissingSeedBytes, got {error:?}"
    );
    assert!(registry.residents().is_empty());
}

#[test]
fn a_seeded_partial_fill_of_a_brand_new_target_keeps_the_seed_outside_the_rectangle() {
    // The positive half of the test above, and the one that would have
    // caught the fabricated zeros: the SAME partial rectangle, now given a
    // seed, must become resident with the seed's own bytes everywhere it
    // did not paint.
    //
    // Expectation derived by hand from the wire, not from the executor.
    // Target is 4x2 RGBA16. `rect(0, 4, 12, 4)` is quarter-pixel
    // (ulx=0, uly=4, lrx=12, lry=4) -> x 0..=3, y 1..=1: the whole of row 1
    // and none of row 0. Fill colour halfword 0xF801 is the memory-interface
    // source itself, so its RGB5 and visible coverage bit round-trip together.
    //
    // The seed is 0x1234 everywhere -- deliberately NOT the fill colour and
    // deliberately not zero, so "kept the seed", "painted the fill" and
    // "fabricated a zero" are three distinguishable outcomes. A seed equal
    // to the fill colour would have passed under the very bug this pins.
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    assert_eq!(candidate.predecessor(), None);
    let seed = [0x12u8, 0x34].repeat(8);
    let completed = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(0, 4, 12, 4),
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        Some(&seed),
    )
    .unwrap().expect_visible("fill visible");
    assert_eq!(
        completed.rectangle(),
        TargetRectangle::try_new(0, 1, 4, 1).unwrap()
    );
    let bytes = completed.device_bytes().device_bytes();
    // Row 0: untouched, so still the seed.
    assert_eq!(
        &bytes[0..8],
        &[0x12, 0x34].repeat(4)[..],
        "row 0 must keep the seed"
    );
    // Row 1: painted with the fill colour.
    assert_eq!(
        &bytes[8..16],
        &[0xF8, 0x01].repeat(4)[..],
        "row 1 must carry the fill"
    );
    // And it publishes, which the old refusal prevented.
    let initialized = candidate.admit_completed_initialization(completed).unwrap();
    assert_eq!(
        initialized.initialized_region().covered(),
        TargetRectangle::try_new(0, 1, 4, 1).unwrap(),
        "the proof must name the rectangle actually covered, not the whole target"
    );
}

/// **The scissor must clip on BOTH axes, and each axis is pinned alone.**
///
/// A parallel three-way differential (wgpu vs RT64 vs reference) measured
/// this backend honouring the scissor horizontally and IGNORING it
/// vertically before the fill clip landed: its `scissor-top-rows-only` case
/// differed by exactly 320x120 pixels -- precisely the scissored-out region
/// -- with RT64, the reference backend and an independent hand-derived key
/// all agreeing against wgpu, while the X-axis counterpart case was
/// byte-identical.
///
/// That asymmetry is the reason these are two tests over one helper rather
/// than one test with a scissor narrowed on both axes. A rectangle clipped
/// correctly in X and not at all in Y still LOOKS clipped, so a fixture that
/// narrows both would pass while Y silently regressed -- the coincidence
/// trap `docs/rt64/RT64-WM2000-HARNESS-TRAPS.md` names.
///
/// Each expectation is derived from the wire, not the executor: the scissor
/// is latched in quarter-pixels and fn64 resolves its pixel bounds as
/// `ceil(q / 4)` on every edge
/// (`RdpScissorRect::quarter_to_pixel_ceil`). That rounding rule is fn64's
/// own reading and is not independently confirmed against an allowed
/// hardware reference.
fn fill_clipped_by(scissor: RdpScissorRect) -> (TargetRectangle, Vec<u8>) {
    // A 4x4 RGBA16 target, seeded 0x1234 everywhere -- neither the fill
    // colour nor zero, so "kept the seed", "painted the fill" and
    // "fabricated a zero" stay three distinguishable outcomes.
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 4, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let seed = [0x12u8, 0x34].repeat(16);
    let completed = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        // The whole 4x4 target, in quarter-pixels: 0..=12 on both axes.
        rect(0, 0, 12, 12),
        scissor,
        Some(&seed),
    )
    .unwrap().expect_visible("fill visible");
    let bytes = completed.device_bytes().device_bytes().to_vec();
    (completed.rectangle(), bytes)
}

#[test]
fn the_scissor_clips_columns_leaving_every_row_present() {
    // Scissor admits columns 0..2 (lrx = 8 quarter-pixels -> ceil(8/4) = 2)
    // and every row. The fill asks for all four columns.
    let (rectangle, bytes) =
        fill_clipped_by(RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 8, 16));
    assert_eq!(
        rectangle,
        TargetRectangle::try_new(0, 0, 2, 4).unwrap(),
        "two columns, all four rows"
    );
    for row in 0..4 {
        let base = row * 8;
        assert_eq!(
            &bytes[base..base + 4],
            &[0xF8, 0x01].repeat(2)[..],
            "row {row} columns 0..2 must be painted"
        );
        assert_eq!(
            &bytes[base + 4..base + 8],
            &[0x12, 0x34].repeat(2)[..],
            "row {row} columns 2..4 are outside the scissor and must keep the seed"
        );
    }
}

#[test]
fn the_scissor_clips_rows_leaving_every_column_present() {
    // The Y counterpart, and the axis the differential measured as broken.
    // Scissor admits rows 0..2 (lry = 8 -> ceil(8/4) = 2) and every column.
    //
    // A backend that clipped X and ignored Y would return a 4x4 rectangle
    // here and paint rows 2 and 3, which the seed assertion below catches.
    let (rectangle, bytes) =
        fill_clipped_by(RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 16, 8));
    assert_eq!(
        rectangle,
        TargetRectangle::try_new(0, 0, 4, 2).unwrap(),
        "all four columns, two rows"
    );
    assert_eq!(
        &bytes[0..16],
        &[0xF8, 0x01].repeat(8)[..],
        "rows 0..2 must be painted across their full width"
    );
    assert_eq!(
        &bytes[16..32],
        &[0x12, 0x34].repeat(8)[..],
        "rows 2..4 are outside the scissor and must keep the seed"
    );
}

#[test]
fn the_scissor_clips_the_low_edge_on_both_axes() {
    // The high edges alone would pass a backend that clamped only `lrx`/
    // `lry`. This narrows `ulx`/`uly` instead: columns 1..4 and rows 1..4
    // (ceil(4/4) = 1 on each low edge).
    let (rectangle, bytes) =
        fill_clipped_by(RdpScissorRect::from_wire_quarter_pixels(0, 4, 4, 16, 16));
    assert_eq!(
        rectangle,
        TargetRectangle::try_new(1, 1, 3, 3).unwrap(),
        "origin moves to (1, 1) and the extent shrinks to 3x3"
    );
    assert_eq!(
        &bytes[0..8],
        &[0x12, 0x34].repeat(4)[..],
        "row 0 is above the scissor and must keep the seed"
    );
    assert_eq!(
        &bytes[8..10],
        &[0x12, 0x34],
        "row 1 column 0 is left of the scissor and must keep the seed"
    );
    assert_eq!(
        &bytes[10..16],
        &[0xF8, 0x01].repeat(3)[..],
        "row 1 columns 1..4 must be painted"
    );
}

#[test]
fn a_rectangle_entirely_outside_the_scissor_refuses_rather_than_drawing_nothing() {
    // **Mutation-driven.** Replacing the `ScissoredAway` return with
    // `Ok(rectangle)` -- a silent no-op -- survived every other test in this
    // file and the whole differential sweep, because no fixture placed a
    // rectangle wholly outside its scissor.
    //
    // The distinction is not cosmetic. A silent `Ok` here returns the
    // UNCLIPPED rectangle, so the executor would then paint the full span
    // the scissor was supposed to suppress, and `plan_rows` would declare
    // writes for it. The refusal is what stops that.
    //
    // Scissor admits columns 0..1 only (lrx = 4 quarter-pixels -> 1); the
    // rectangle starts at column 2, so nothing survives.
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 4, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let seed = [0x12u8, 0x34].repeat(16);
    let outcome = execute_fill_rectangle(
        &candidate,
        fill_cycle_other_mode(),
        FillColor::from_wire(0xF801_F801),
        rect(8, 0, 12, 12), // columns 2..=3
        RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 4, 16),
        Some(&seed),
    )
    .expect("scissored-away fill is a valid 0-pixel draw");
    assert_eq!(outcome, crate::targets::PrimitiveClip::Empty);
    assert!(registry.residents().is_empty(), "nothing may be published");
}

/// fn64/fn64#354's refusal applies only to a fill that covers a pixel: two
/// cycles, `IM_RD` clear, cycle 0 blending against memory. A scissored-away
/// twin is a valid empty draw. With cycle 0 `A = Shade`, which a fill cannot
/// supply, #354 still takes precedence over `UnsupportedBlendShadeAlpha`, as
/// in every other lane.
#[test]
fn two_cycle_memory_handoff_refuses_only_a_visible_combined_fill() {
    // G_CC_PRIMITIVE in both cycles.
    let combine = crate::CombineParams::from_wire(0x00FF_FFFF, 0xFFFD_F6FB);
    let run = |cycle0_a: u32, scissor: RdpScissorRect| {
        let other_mode = OtherMode::from_wire(
            (1 << 20) | (3 << 4) | (3 << 6),
            (cycle0_a << 26) | (1 << 22) | (1 << 20),
        );
        let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
        let key = key_at(FIXTURE_START, 4, 4, ColorTargetFormat::Rgba16);
        let candidate = registry.begin_candidate(key).unwrap();
        let mut resident = Some([0x12u8, 0x34].repeat(16));
        execute_combined_fill_rectangle_owned(
            &candidate,
            other_mode,
            combine,
            crate::Color4::from_wire(0),
            crate::PrimColor::default(),
            crate::Color4::from_wire(0),
            crate::Color4::from_wire(0),
            rect(8, 0, 12, 12),
            scissor,
            &mut resident,
            &mut None,
        )
        .map(|clip| matches!(clip, crate::targets::PrimitiveClip::Empty))
    };
    // `A` wire 0 is the combined alpha, 2 is shade alpha.
    for cycle0_a in [0, 2] {
        assert_eq!(
            run(
                cycle0_a,
                RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 4, 16)
            ),
            Ok(true),
            "scissored away, A wire {cycle0_a}"
        );
        assert_eq!(
            run(
                cycle0_a,
                RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 16, 16)
            ),
            Err(FillExecutionError::CombinedPipeline(
                TexrectExecutionError::UnsupportedTwoCycleMemoryBlendHandoff(
                    crate::blend::TwoCycleMemoryHandoff {
                        cycles: {
                            let low =
                                OtherMode::from_wire(0, (cycle0_a << 26) | (1 << 22) | (1 << 20));
                            [
                                crate::blend::ResolvedBlendCycle::from_wire(low.blender_cycle_1()),
                                crate::blend::ResolvedBlendCycle::from_wire(low.blender_cycle_2()),
                            ]
                        },
                        force_blend: false,
                        antialias: false,
                    }
                )
            )),
            "visible, A wire {cycle0_a}"
        );
    }
}

/// A two-cycle combined fill with `IM_RD` clear that reads memory only in
/// cycle 1 is admitted (fn64/fn64#354 covers cycle 0 only). The identity
/// cycle 0 leaves the primitive color, and cycle 1 blends it half over the
/// destination with `FORCE_BL`, the value `fn64-render-reference` stores in
/// `two_cycle_memory_read_only_in_cycle_1_blends_like_one_cycle`.
#[test]
fn two_cycle_memory_read_only_in_cycle_1_blends_like_the_reference() {
    // G_CC_PRIMITIVE in both cycles.
    let combine = crate::CombineParams::from_wire(0x00FF_FFFF, 0xFFFD_F6FB);
    // Low word: cycle 1 M = memory (bit 20), FORCE_BL, CVG_DST_WRAP.
    let other_mode =
        OtherMode::from_wire((1 << 20) | (3 << 4) | (3 << 6), (1 << 20) | 0x4000 | 0x0100);
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 4, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    // RGB5 (2, 2, 2) = (16, 16, 16), coverage bit set.
    let mut resident = Some([0x10u8, 0x85].repeat(16));
    let draw = execute_combined_fill_rectangle_owned(
        &candidate,
        other_mode,
        combine,
        crate::Color4::from_wire(0),
        crate::PrimColor::from_wire(0, 0xF808_F080),
        crate::Color4::from_wire(0),
        crate::Color4::from_wire(0),
        rect(0, 0, 4, 4),
        RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 16, 16),
        &mut resident,
        &mut None,
    )
    .expect("a cycle-1-only memory read is admitted")
    .expect_visible("the fill covers pixel (0, 0)");
    let bytes = draw.device_bytes().device_bytes();
    assert_eq!(u16::from_be_bytes([bytes[0], bytes[1]]), 0x8061);
}

/// One-cycle combined fill of a 4x4 RGBA16 target seeded with `SEED`, under
/// the one-cycle program named by its eight slot indices.
fn one_cycle_combined_fill(
    color: [u32; 4],
    alpha: [u32; 4],
    other_mode_low: u32,
) -> Result<Vec<u8>, FillExecutionError> {
    const SEED: [u8; 2] = [0x10, 0x85];
    let (low, high) = crate::wire_words::combine_wire(color, alpha);
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 4, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let mut resident = Some(SEED.repeat(16));
    let draw = execute_combined_fill_rectangle_owned(
        &candidate,
        OtherMode::from_wire(0, other_mode_low),
        crate::CombineParams::from_wire(low, high),
        crate::Color4::from_wire(0x2040_6080),
        crate::PrimColor::from_wire(0, 0xF808_F0FF),
        crate::Color4::from_wire(0x0000_0080),
        crate::Color4::from_wire(0),
        rect(0, 0, 16, 16),
        RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 16, 16),
        &mut resident,
        &mut None,
    )?;
    Ok(match draw {
        crate::targets::PrimitiveClip::Visible(write) => {
            write.device_bytes().device_bytes().to_vec()
        }
        crate::targets::PrimitiveClip::Empty => panic!("the fill covers the whole target"),
    })
}

/// A combined fill has no texture coordinates or tile, so `TEXEL1` in the
/// colour multiplier reads zero like `TEXEL0` (`docs/HARDWARE-AMBIGUITY.md`
/// entry 10).
#[test]
fn a_combined_fill_reads_texel1_as_zero_in_the_color_multiplier() {
    // (PRIMITIVE - ZERO) * C + ENVIRONMENT; alpha passes ENVIRONMENT through.
    let fill = |c: u32| one_cycle_combined_fill([3, 8, c, 5], [7, 7, 7, 5], 0);
    let texel1 = fill(2).expect("a combined fill admits TEXEL1");
    assert_eq!(texel1, fill(16).unwrap(), "TEXEL1 reads as ZERO");
    assert_ne!(texel1, fill(3).unwrap(), "the multiplier slot is observable");
}

/// [`a_combined_fill_reads_texel1_as_zero_in_the_color_multiplier`] for
/// alpha slot A, observed through threshold alpha compare against a blend
/// alpha of 0x80: `(A - ENVIRONMENT) * PRIMITIVE + ENVIRONMENT` with a
/// primitive alpha of 0xFF is `A`.
#[test]
fn a_combined_fill_reads_texel1_as_zero_in_alpha_slot_a() {
    const ALPHA_COMPARE_THRESHOLD: u32 = 1;
    let fill = |a: u32| one_cycle_combined_fill([8, 8, 16, 3], [a, 5, 3, 5], ALPHA_COMPARE_THRESHOLD);
    let seed = [0x10u8, 0x85].repeat(16);
    let texel1 = fill(2).expect("a combined fill admits TEXEL1");
    assert_eq!(texel1, fill(7).unwrap(), "TEXEL1 reads as ZERO");
    assert_eq!(texel1, seed, "a zero alpha fails the threshold everywhere");
    assert_ne!(fill(6).unwrap(), seed, "alpha slot A is observable");
}

const TEXEL_ZERO_CENSUS_CHILD: &str = "FN64_POWER_ON_CENSUS_CHILD";

/// Child half of `each_combined_fill_reading_a_texel_counts_one_diag` (the
/// census is process-global, so it runs alone in its own process).
#[test]
fn combined_fill_texel_zero_census_child() {
    if !crate::diag_env::diag_env_present(TEXEL_ZERO_CENSUS_CHILD) {
        return;
    }
    fn64_diag::arm();
    // (PRIMITIVE - ZERO) * C + ENVIRONMENT with C = TEXEL1, TEXEL0, PRIMITIVE.
    for c in [2, 1, 3] {
        one_cycle_combined_fill([3, 8, c, 5], [7, 7, 7, 5], 0).unwrap();
    }
    for entry in fn64_diag::snapshot() {
        if entry.kind == fn64_diag::Kind::Unmodeled {
            println!("\nCENSUS {:?} {} {}", entry.kind, entry.id, entry.count);
        }
    }
}

/// A combined fill that reads `TEXEL0` or `TEXEL1` counts one `Unmodeled`
/// diag per draw; one that reads neither counts nothing.
#[test]
fn each_combined_fill_reading_a_texel_counts_one_diag() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "targets::fill::tests::combined_fill_texel_zero_census_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(TEXEL_ZERO_CENSUS_CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split_once("CENSUS ").map(|(_, row)| row))
        .collect();
    assert_eq!(rows, ["Unmodeled rdp.combined_fill_texel_zero 2"]);
}
