use super::geometry::{clip_texrect_extent, ClippedTexrectExtent};
use super::*;

/// A 64x64 RGBA16 colour target, the extent every case below clips
/// against as its *second* bound.
const TARGET_WIDTH: u32 = 64;
const TARGET_HEIGHT: u32 = 64;

/// A texrect covering `[left, right) x [top, bottom)` with a texcoord
/// ramp whose endpoints are distinct, so a test can tell whether the
/// ramp moved when the rectangle was clipped.
///
/// The S10.5 endpoints are passed as `f32` pixels because that is the
/// domain `try_from_viewport_and_texcoords` recovers from; `s / 32.0`
/// inverts its own `* 32.0`.
fn draw(left: i32, top: i32, right: i32, bottom: i32, s_end: i16, t_end: i16) -> TexrectDraw {
    TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels {
            left,
            top,
            right,
            bottom,
        },
        [0.0, 0.0],
        [f32::from(s_end) / 32.0, f32::from(t_end) / 32.0],
    )
    .unwrap()
}

fn clip(
    draw: TexrectDraw,
    scissor: RdpScissorRect,
) -> crate::targets::PrimitiveClip<ClippedTexrectExtent> {
    clip_texrect_extent(draw, Some(scissor), TARGET_WIDTH, TARGET_HEIGHT)
}

/// A scissor genuinely TIGHTER than the colour target on every edge.
///
/// Hand-derived from the wire layout, not from the code under test.
/// Public libultra's `gDPSetScissor` encodes each coordinate multiplied
/// by four into one of four twelve-bit fields
/// (`ultra64/gbi.h:4794-4804`),
/// so a pixel bound is the quarter value divided by four:
///
/// - `ulx = 40` quarter-pixels -> first column `40 / 4 = 10`
/// - `lrx = 240` quarter-pixels -> column limit `240 / 4 = 60`
/// - `uly = 20` quarter-pixels -> first row `20 / 4 = 5`
/// - `lry = 200` quarter-pixels -> row limit `200 / 4 = 50`
///
/// Every bound is strictly inside `0..64`, so a result that matched the
/// target extent instead of this rect would be visibly wrong -- which is
/// the whole point of choosing it. A scissor equal to the target would
/// give the same answer under either precedence and prove nothing.
fn tight_scissor() -> RdpScissorRect {
    RdpScissorRect::from_wire_quarter_pixels(0, 40, 20, 240, 200)
}

/// A scissor genuinely LOOSER than the colour target: 0..512
/// quarter-pixels is 0..128 pixels, twice the target's 64. The target
/// extent must win here, and the tight case above must NOT win, so the
/// pair together pins the precedence rather than one bound happening to
/// be right.
fn loose_scissor() -> RdpScissorRect {
    RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 512, 512)
}

/// Wide-open, exactly the target: 64 pixels = 256 quarter-pixels.
fn exact_scissor() -> RdpScissorRect {
    RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 256, 256)
}

/// **The replacement for the old "outside the target is refused"
/// assertion.** A full-target rectangle under a tighter scissor is
/// CLIPPED to the scissor, not refused and not clipped to the target.
///
/// Pinned RT64 intersects the scissor and draw rectangles and retains a
/// non-empty intersection rather than rejecting the primitive
/// (`rt64/src/hle/rt64_rdp.cpp:1214-1223`).
/// fn64's own reference renderer clamps identically at
/// `fn64-render-reference/src/raster/draw.rs:197-203`.
#[test]
fn a_rectangle_under_a_tighter_scissor_is_clipped_to_the_scissor_not_the_target() {
    let rect = draw(0, 0, 64, 64, 64, 64);
    let clipped = clip(rect, tight_scissor()).expect_visible("a clipped rectangle still draws");
    assert_eq!(
        clipped.columns(),
        10..60,
        "hand-derived from ulx=40, lrx=240"
    );
    assert_eq!(clipped.rows(), 5..50, "hand-derived from uly=20, lry=200");
    // Distinguishes the scissor from the target: had the clip used the
    // 64x64 extent, the answer would have been the full 0..64 span.
    assert_ne!(clipped.columns(), 0..TARGET_WIDTH);
    assert_ne!(clipped.rows(), 0..TARGET_HEIGHT);
}

/// The precedence's other half: when the scissor is LOOSER than the
/// target, the target's extent is what bounds the write. Neither bound
/// substitutes for the other -- this case and the tight case above
/// disagree about the answer, so a clip that consulted only one of them
/// fails one of the two.
#[test]
fn a_rectangle_under_a_looser_scissor_is_clipped_to_the_target_extent() {
    // A rectangle overhanging the target on both axes -- exactly the
    // shape the old `OutsideTarget` refusal rejected outright.
    let rect = draw(32, 32, 96, 96, 64, 64);
    let clipped = clip(rect, loose_scissor()).expect_visible("an overhanging rectangle still draws");
    // Offsets are relative to the rectangle's own origin at (32, 32):
    // screen span [32, min(96, 128, 64)) = [32, 64), so offsets 0..32.
    assert_eq!(clipped.columns(), 0..32);
    assert_eq!(clipped.rows(), 0..32);
    // Had the loose scissor won, the span would have run to offset 64.
    assert_ne!(clipped.columns(), 0..64);
}

/// A rectangle fully inside both bounds is untouched -- the clip must
/// not narrow content that nothing asked it to narrow.
#[test]
fn a_rectangle_inside_both_bounds_keeps_its_whole_span() {
    let rect = draw(16, 16, 48, 48, 32, 32);
    let clipped = clip(rect, exact_scissor()).expect_visible("an interior rectangle draws whole");
    assert_eq!(clipped.columns(), 0..32);
    assert_eq!(clipped.rows(), 0..32);
}

#[test]
fn fractional_fill_scissors_select_pixel_centres_at_both_edges() {
    let rect = draw(0, 0, 64, 64, 64, 64);
    for (phase, offset) in [(0, 0), (1, 0), (2, 0), (3, 1)] {
        let scissor = RdpScissorRect::from_wire_quarter_pixels(
            0, 40 + phase, 40 + phase, 240 + phase, 240 + phase,
        );
        let clipped = clip(rect, scissor).expect_visible("fractional scissor");
        assert_eq!(clipped.columns(), 10 + offset..60 + offset);
        assert_eq!(clipped.rows(), 10 + offset..60 + offset);
    }
}

#[test]
fn a_rectangle_entirely_outside_the_scissor_clips_empty() {
    let rect = draw(0, 0, 8, 8, 8, 8);
    assert_eq!(clip(rect, tight_scissor()), crate::targets::PrimitiveClip::Empty);
}

#[test]
fn an_extent_empty_on_only_the_x_axis_clips_empty() {
    let rect = draw(0, 0, 8, 64, 8, 64);
    assert_eq!(clip(rect, tight_scissor()), crate::targets::PrimitiveClip::Empty);
}

#[test]
fn an_extent_empty_on_only_the_y_axis_clips_empty() {
    let rect = draw(0, 0, 64, 4, 64, 4);
    assert_eq!(clip(rect, tight_scissor()), crate::targets::PrimitiveClip::Empty);
}

#[test]
fn a_reversed_scissor_clips_empty() {
    let rect = draw(0, 0, 64, 64, 64, 64);
    let reversed = RdpScissorRect::from_wire_quarter_pixels(0, 200, 200, 40, 40);
    assert_eq!(clip(rect, reversed), crate::targets::PrimitiveClip::Empty);
}

#[test]
fn a_rectangle_entirely_past_the_target_extent_clips_empty() {
    let rect = draw(80, 80, 96, 96, 16, 16);
    assert_eq!(clip(rect, loose_scissor()), crate::targets::PrimitiveClip::Empty);
}

/// **The texture ramp must NOT slide when the rectangle is clipped.**
///
/// fn64 evaluates S/T from offsets relative to the unclipped rectangle,
/// so clipping changes only the surviving screen extent and does not
/// rebase the texture ramp. This is fn64's own reading of the rule and
/// is not independently confirmed against an allowed hardware reference.
///
/// This is why the clip returns OFFSETS into the rectangle rather than
/// a narrowed `TexrectDraw`: rebasing the ramp onto the clipped left
/// edge would slide the texture sideways by the clipped amount. The
/// case is chosen so the two answers differ -- at clipped offset 10 the
/// correct S is 10, while a rebased ramp would sample 0 there.
#[test]
fn clipping_does_not_move_the_texture_coordinate_ramp() {
    // 64 pixels wide, S running 0..64 in S10.5 raw units: one raw unit
    // per pixel, so `s_at(n) == n` exactly.
    let rect = draw(0, 0, 64, 64, 64, 64);
    let clipped = clip(rect, tight_scissor()).expect_visible("clipped rect visible");
    let first = clipped.columns().start;
    assert_eq!(first, 10, "the tight scissor's own first column");
    // Sampled at the clipped offset, which is the offset from the
    // UNCLIPPED origin -- so the first drawn pixel reads texel 10.
    assert_eq!(rect.s_at(first), 10);
    assert_eq!(rect.t_at(clipped.rows().start), 5);
    // A rebased ramp would have read texel 0 at the first drawn pixel.
    assert_ne!(rect.s_at(first), 0);
}

#[test]
fn field_scissor_selects_absolute_rows_after_target_clipping() {
    let rect = draw(0, 1, 64, 64, 64, 64);
    for mode in 0..4 {
        let scissor = RdpScissorRect::from_wire_quarter_pixels(mode, 40, 20, 240, 300);
        let clipped = clip(rect, scissor).expect_visible("visible field");
        let rows: Vec<_> = clipped.rows().step_by(clipped.row_step as usize).map(|y| y + 1).collect();
        let expected: Vec<_> = (5..64).filter(|y| mode < 2 || y % 2 == u32::from(mode & 1)).collect();
        assert_eq!(rows, expected);
    }
}

/// Each of the four coordinates reaches its own axis and end. A clip
/// that transposed X and Y, or swapped the two ends of one axis, would
/// pass every symmetric fixture above; this one is deliberately
/// asymmetric in all four values so no pair coincides.
#[test]
fn each_scissor_coordinate_drives_its_own_axis_and_end() {
    let rect = draw(0, 0, 64, 64, 64, 64);
    // ulx=4q->1, uly=12q->3, lrx=180q->45, lry=100q->25. All distinct.
    let scissor = RdpScissorRect::from_wire_quarter_pixels(0, 4, 12, 180, 100);
    let clipped = clip(rect, scissor).expect_visible("an asymmetric scissor still draws");
    assert_eq!(clipped.columns(), 1..45);
    assert_eq!(clipped.rows(), 3..25);
}

#[test]
fn shared_pixel_bounds_helper_handles_absent_scissor_and_matches_texrect_extent() {
    let bounds = clip_texrect_pixel_bounds(10..80, 5..70, None, TARGET_WIDTH, TARGET_HEIGHT)
        .expect_visible("unscissored overhanging rect clips to target bounds");
    assert_eq!(bounds.left(), 10);
    assert_eq!(bounds.top(), 5);
    assert_eq!(bounds.right(), TARGET_WIDTH);
    assert_eq!(bounds.bottom(), TARGET_HEIGHT);

    assert_eq!(
        clip_texrect_pixel_bounds(64..80, 0..16, None, TARGET_WIDTH, TARGET_HEIGHT),
        crate::targets::PrimitiveClip::Empty
    );

    // Exhaustive small-grid sweep across viewports, scissors (None, whole-pixel,
    // fractional .25/.50/.75, reversed), and extents (including >= 16384 where a
    // synthetic u16 quarter-pixel scissor would saturate) proving planner and
    // executor agree identically by construction.
    let viewports = [
        (-5, -3, 8, 4),
        (-5, 0, -1, 4),
        (2, -8, 4, 0),
        (i32::MIN, -1, 4, 4),
        (0, 0, 16, 8),
        (1, 0, 9, 7),
        (14, 5, 20, 11),
        (16, 0, 20, 4),
        (0, 8, 8, 12),
        (16380, 16380, 16390, 16390),
    ];
    let scissors = [
        None,
        Some(RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 64, 32)),
        Some(RdpScissorRect::from_wire_quarter_pixels(0, 11, 7, 27, 19)),
        Some(RdpScissorRect::from_wire_quarter_pixels(0, 5, 6, 21, 22)),
        Some(RdpScissorRect::from_wire_quarter_pixels(0, 40, 20, 12, 8)),
        Some(RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0, 0)),
    ];
    let extents = [(16u32, 8u32), (8, 4), (0, 8), (16, 0), (16384, 16384), (65535, 65535)];

    for (left, top, right, bottom) in viewports {
        let rect = draw(left, top, right, bottom, 8, 8);
        for scissor in scissors {
            for (extent_width, extent_height) in extents {
                let [columns, rows] = TexrectDraw::screen_bounds(RectViewportPixels {
                    left,
                    top,
                    right,
                    bottom,
                });
                let planned =
                    clip_texrect_pixel_bounds(columns, rows, scissor, extent_width, extent_height);
                let executed = clip_texrect_extent(rect, scissor, extent_width, extent_height);
                match (planned, executed) {
                    (
                        crate::targets::PrimitiveClip::Empty,
                        crate::targets::PrimitiveClip::Empty,
                    ) => {}
                    (
                        crate::targets::PrimitiveClip::Visible(bounds),
                        crate::targets::PrimitiveClip::Visible(extent),
                    ) => {
                        assert_eq!(bounds.left(), rect.left() + extent.columns().start);
                        assert_eq!(bounds.right(), rect.left() + extent.columns().end);
                        assert_eq!(bounds.top(), rect.top() + extent.rows().start);
                        assert_eq!(bounds.bottom(), rect.top() + extent.rows().end);
                    }
                    (planned, executed) => panic!(
                        "planner/executor clip mismatch for rect=({left},{top},{right},{bottom}) \
                         scissor={scissor:?} extent={extent_width}x{extent_height}: \
                         planned={planned:?} executed={executed:?}"
                    ),
                }
            }
        }
    }
}

#[test]
fn negative_origin_preserves_unclipped_steps_and_field_parity() {
    let rect = draw(-3, -2, 5, 4, 256, -192);
    let scissor = RdpScissorRect::from_wire_quarter_pixels(3, 4, 0, 64, 64);
    let visible = clip(rect, scissor).expect_visible("odd rows survive");
    assert_eq!(
        visible
            .rows()
            .step_by(visible.row_step as usize)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    assert_eq!(visible.columns(), 1..5);
    assert_eq!(rect.coordinates_at(1, 1), (128, -96));
    assert_eq!(rect.coordinates_at(0, 1), (96, -96));
    assert_eq!(rect.with_flipped_axes().coordinates_at(0, 1), (128, -72));
    let wire = TexrectDraw::try_from_planned_wire(
        RectViewportPixels {
            left: -3,
            top: -2,
            right: 5,
            bottom: 4,
        },
        10,
        20,
        -99,
        65,
        false,
        true,
        1,
        0,
    )
    .unwrap();
    assert_eq!(wire.coordinates_at(1, 1), (0, 30));
    for outside in [draw(-4, -2, 0, 5, 32, 32), draw(2, -3, 9, -1, 32, 32)] {
        assert!(matches!(
            clip(outside, scissor),
            crate::targets::PrimitiveClip::Empty
        ));
    }
}
