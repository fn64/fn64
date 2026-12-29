use fn64_render_ir::PhysicalMemoryLayout;

use super::super::fragment::{TexrectBlendRegisters, TexrectShading};
use super::super::{
    ColorTargetExtent, ColorTargetFormat, ColorTargetKey, ColorTargetRegistry, TargetError,
};
use super::*;

/// Every fixture in this module draws an UNTEXTURED triangle, so each names
/// the absent binding through one alias rather than repeating a turbofish.
/// The type parameter must still be named -- `None` alone leaves `S`
/// unconstrained -- and `PhysicalTmemState` is the natural witness: it is the
/// image a load-free packet's triangle would actually be handed.
const NO_TEXTURE: Option<RawTriangleTexture<'static, crate::tmem::PhysicalTmemState>> = None;

use crate::raw_dpc::RawTriangle;
use crate::{Color4, CombineParams, PrimColor};

mod row_command_bins;
mod closed_programs;
mod env_texel_lerp;
mod shade_alpha;
mod span_programs;
mod stepping_differential;

const RDRAM_BYTES: u32 = 8 * 1024 * 1024;
const FIXTURE_START: u32 = 0x400;

/// `SetPrimColor`'s RGBA word. Every channel distinct, none 0x00 or 0xFF, so
/// a channel swap or a dropped channel is visible in the packed RGBA16.
const PRIM_WIRE: u32 = 0x80FF_4080;
/// `SetPrimColor`'s `w0`: `lod_frac` in bits 0:7, `lod_min` in 8:12. The
/// flat program reads neither, so a non-zero value catches a leak.
const PRIM_LOD_W0: u32 = 0x0540;
const ENV_WIRE: u32 = 0xFF00_80FF;

fn layout() -> PhysicalMemoryLayout {
    PhysicalMemoryLayout::try_new(RDRAM_BYTES).unwrap()
}

fn key_at(width: u32, height: u32) -> ColorTargetKey {
    ColorTargetKey::try_new(
        layout().address(FIXTURE_START).unwrap(),
        ColorTargetExtent::try_new(width, height).unwrap(),
        ColorTargetFormat::Rgba16,
    )
    .unwrap()
}

/// `(Zero - Zero) * Zero + Primitive` in the second bitfield slice: the
/// combined colour is the primitive register, verbatim.
///
/// Slot indices are each slot's own out-of-table `Zero` (`A = 8`, `B = 8`,
/// `C = 16`, alpha `= 7`) with `D = 3`, which is `Primitive` in
/// `colorInputD` and `alphaInputABD` alike. Packed by the same bit layout
/// `texrect.rs`'s own `pack_second_cycle` uses:
///   low  = (A << 5) | C
///   high = (B << 24) | (D << 6) | (alphaA << 21) | (alphaB << 3)
///          | (alphaC << 18) | alphaD
fn flat_primitive_program() -> CombineParams {
    let (ca, cb, cc, cd) = (8u32, 8u32, 16u32, 3u32);
    let (aa, ab, ac, ad) = (7u32, 7u32, 7u32, 3u32);
    let low = (ca << 5) | cc;
    let high = (cb << 24) | (cd << 6) | (aa << 21) | (ab << 3) | (ac << 18) | ad;
    CombineParams::from_wire(low, high)
}

fn flat_shading() -> TexrectShading {
    TexrectShading::new(
        flat_primitive_program(),
        Color4::from_wire(ENV_WIRE),
        PrimColor::from_wire(PRIM_LOD_W0, PRIM_WIRE),
    )
}

#[test]
fn triangle_texel1_conversion_decodes_all_modes_before_sampling() {
    use crate::state::TextureFilter;
    for usage in [CombinerTileUsage::Tile1Only, CombinerTileUsage::BothTiles] {
        for encoding in 0..8 {
            let mode = OtherMode::from_wire((1 << 20) | (2 << 12) | (encoding << 9), 0);
            let sampling = TriangleSampling::resolve(mode, usage, flat_shading());
            let (filter, converts) = match encoding {
                0 => (TextureFilter::Point, true),
                5 => (TextureFilter::Bilinear, true),
                6 => (TextureFilter::Bilinear, false),
                _ => {
                    assert!(
                        matches!(sampling, Err(TexrectExecutionError::ReservedTextureConvert { mode }) if u32::from(mode) == encoding)
                    );
                    continue;
                }
            };
            let sampling = sampling.unwrap();
            assert_eq!(sampling.filter, filter);
            assert_eq!(sampling.convert.is_some(), converts);
        }
    }
}

/// One-cycle `OtherMode` with every post-combiner stage at its identity:
/// no alpha compare, no dither, no coverage-times-alpha, blending disabled.
fn one_cycle_other_mode() -> OtherMode {
    OtherMode::from_wire(0, 0)
}

/// Builds one flat (opcode 0x08) triangle from its ten wire fields, through
/// the REAL decoder -- never by constructing the struct directly, so these
/// tests exercise the same decode the stream does.
#[allow(clippy::too_many_arguments)]
fn triangle(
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
) -> RawTriangle {
    let w0 = (u32::from(lft) << 23) | (yl as u16 as u32);
    let w1 = ((ym as u16 as u32) << 16) | (yh as u16 as u32);
    let mut bytes = Vec::with_capacity(32);
    for word in [
        w0,
        w1,
        xl as u32,
        dxldy as u32,
        xh as u32,
        dxhdy as u32,
        xm as u32,
        dxmdy as u32,
    ] {
        bytes.extend_from_slice(&word.to_be_bytes());
    }
    RawTriangle::decode(0x08, &bytes).expect("a base-edge triangle is 32 bytes")
}

/// The vertical-edged triangle the decoder tests use: left edge at x = 2,
/// right edge at x = 6, scanlines 0..3.
fn box_triangle() -> RawTriangle {
    triangle(true, 3 << 2, 3 << 2, 0, 6 << 16, 0, 2 << 16, 0, 6 << 16, 0)
}

/// The primitive colour packed to RGBA16 5/5/5/1, big-endian, derived by
/// hand from `PRIM_WIRE` and nothing else.
///
///   R = 0x80 >> 3 = 0x10, G = 0xFF >> 3 = 0x1F, B = 0x40 >> 3 = 0x08,
///   A = 0x80 -> the RGBA16 coverage/alpha bit. `write_pixel`'s RGBA16 arm
///   packs `(R << 11) | (G << 6) | (B << 1) | A_bit`.
///   = (0x10 << 11) | (0x1F << 6) | (0x08 << 1) | 1
///   = 0x8000 | 0x07C0 | 0x0010 | 1 = 0x87D1
const PRIM_RGBA16: [u8; 2] = [0x87, 0xD1];

/// The `ResourceAccess` run a DECODER would declare for `triangle` against
/// `key`, built here by the same arithmetic `plan_raw_triangle` uses, then
/// truncated or extended to `declared_rows` so a test can hand the executor
/// a run that deliberately disagrees.
///
/// `declared_rows == None` means "exactly what the decoder would declare".
fn declared_accesses(
    key: ColorTargetKey,
    triangle: &RawTriangle,
    declared_rows: Option<usize>,
) -> Vec<fn64_render_ir::ResourceAccess> {
    let extent = key.extent();
    let mut rows = crate::raw_dpc::triangle_span::covered_rows(
        triangle,
        extent.width(),
        // The decoder's own bound: installed RDRAM and a fixed row cap, NOT
        // this target's height. Using the height here would make the two
        // walks agree by construction and the guard untestable.
        4096,
    );
    if let Some(count) = declared_rows {
        while rows.len() > count {
            rows.pop();
        }
        while rows.len() < count {
            let mut extra = *rows.last().expect("at least one row");
            extra.y += 1;
            rows.push(extra);
        }
    }
    let layout = layout();
    let base = key.address().get();
    let bpp = key.format().bytes_per_pixel();
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let start = base + (row.y * extent.width() + row.x0) * bpp;
            let end = start + (row.x1 - row.x0) * bpp;
            fn64_render_ir::ResourceAccess::try_new(
                fn64_render_ir::OperationId::new(index as u32),
                fn64_render_ir::AccessMode::Write,
                fn64_render_ir::AccessPurpose::RenderTarget,
                fn64_render_ir::ResourceRegion::Rdram {
                    resource: fn64_render_ir::RdramResource::ColorFramebuffer,
                    range: layout.range(start, end).expect("inside the fixture layout"),
                },
            )
            .expect("a well-formed render-target write")
        })
        .collect()
}

fn run(
    key: ColorTargetKey,
    triangle: &RawTriangle,
    resident: &[u8],
    declared_rows: usize,
) -> Result<Vec<u8>, TexrectExecutionError> {
    let declared = declared_accesses(key, triangle, Some(declared_rows));
    run_with(key, triangle, resident, &declared)
}

fn run_with(
    key: ColorTargetKey,
    triangle: &RawTriangle,
    resident: &[u8],
    declared: &[fn64_render_ir::ResourceAccess],
) -> Result<Vec<u8>, TexrectExecutionError> {
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let completed = execute_raw_triangle(
        &candidate,
        one_cycle_other_mode(),
        triangle,
        flat_shading(),
        TexrectBlendRegisters::default(),
        resident,
        declared,
        NO_TEXTURE,
        None,
    )?;
    Ok(completed.device_bytes().device_bytes().to_vec())
}

/// A resident buffer whose every byte is a recognizable non-zero sentinel,
/// so "the raster wrote here" and "the resident's byte survived" are
/// distinguishable at every pixel.
fn sentinel_resident(key: ColorTargetKey) -> Vec<u8> {
    vec![0x5A; key.extent().pixels() as usize * 2]
}

#[test]
fn owned_and_borrowed_resident_inputs_produce_identical_triangle_bytes() {
    let key = key_at(8, 4);
    let triangle = box_triangle();
    let resident = sentinel_resident(key);
    let declared = declared_accesses(key, &triangle, None);

    let execute = |input| {
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        execute_raw_triangle(
            &candidate,
            one_cycle_other_mode(),
            &triangle,
            flat_shading(),
            TexrectBlendRegisters::default(),
            input,
            &declared,
            NO_TEXTURE,
            None,
        )
        .unwrap()
        .device_bytes()
        .device_bytes()
        .to_vec()
    };

    let borrowed = execute(std::borrow::Cow::Borrowed(resident.as_slice()));
    // The ownership mode is the variable under test; both executions must
    // begin from identical bytes without coupling their input lifetimes.
    let owned_resident = resident.clone();
    let owned = execute(std::borrow::Cow::Owned(owned_resident));
    assert_eq!(owned, borrowed);

    // ------------------------------------------------------------------
    // Independent oracle (follow-up 5.1b).
    //
    // The assertion above is lane-vs-lane: both arms run
    // `execute_raw_triangle` and differ only in the ownership of the input
    // slice, so a rasterizer producing garbage -- or nothing -- leaves it
    // green. The variable under test is genuinely the plumbing, so the
    // oracle here is the same hand-computed frame
    // `a_flat_triangle_writes_the_primitive_colour_into_exactly_its_covered_pixels`
    // asserts against on this exact fixture: the box triangle over an 8x4
    // RGBA16 target covers x in 2..6 on rows 0..3, those pixels hold
    // `PRIM_RGBA16`, and every other pixel keeps the 0x5A sentinel.
    assert_eq!(borrowed.len(), 8 * 4 * 2);
    let mut covered_pixels = 0usize;
    for y in 0..4usize {
        for x in 0..8usize {
            let offset = (y * 8 + x) * 2;
            let pixel = [borrowed[offset], borrowed[offset + 1]];
            if y < 3 && (2..6).contains(&x) {
                covered_pixels += 1;
                assert_eq!(
                    pixel, PRIM_RGBA16,
                    "pixel ({x},{y}) is inside the triangle and must hold the primitive colour"
                );
            } else {
                assert_eq!(
                    pixel,
                    [0x5A, 0x5A],
                    "pixel ({x},{y}) is outside the triangle and must keep the resident's byte"
                );
            }
        }
    }
    // Non-vacuity: the oracle cannot be satisfied by "nothing drawn".
    assert_ne!(
        borrowed, resident,
        "the ownership differential must actually write pixels"
    );
    assert_eq!(covered_pixels, 12, "the box triangle covers 4x3 pixels");
}

// ---------------------------------------------------------------------------
// The bytes a flat triangle actually produces
// ---------------------------------------------------------------------------

#[test]
fn a_flat_triangle_writes_the_primitive_colour_into_exactly_its_covered_pixels() {
    // 8x4 RGBA16 target; the box triangle covers pixels x 2..6 on rows 0..3.
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let bytes = run(key, &box_triangle(), &resident, 3).expect("a flat triangle rasterizes");
    assert_eq!(bytes.len(), 8 * 4 * 2);
    for y in 0..4usize {
        for x in 0..8usize {
            let offset = (y * 8 + x) * 2;
            let pixel = [bytes[offset], bytes[offset + 1]];
            let covered = y < 3 && (2..6).contains(&x);
            if covered {
                assert_eq!(
                    pixel, PRIM_RGBA16,
                    "pixel ({x},{y}) is inside the triangle and must hold the primitive colour"
                );
            } else {
                assert_eq!(
                    pixel,
                    [0x5A, 0x5A],
                    "pixel ({x},{y}) is outside the triangle and must keep the resident's byte"
                );
            }
        }
    }
}

#[test]
fn the_written_colour_comes_from_the_latched_program_not_a_constant() {
    // Mutation guard: a hardcoded primitive-colour write would pass the test
    // above. Swap `SetPrimColor` for a different register value through the
    // SAME program and the bytes must change accordingly.
    //
    // Prim = 0x0000_00FF -> R = G = B = 0, A = 0xFF.
    //   packed = (0 << 11) | (0 << 6) | (0 << 1) | 1 = 0x0001
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let shading = TexrectShading::new(
        flat_primitive_program(),
        Color4::from_wire(ENV_WIRE),
        PrimColor::from_wire(PRIM_LOD_W0, 0x0000_00FF),
    );
    let completed = execute_raw_triangle(
        &candidate,
        one_cycle_other_mode(),
        &box_triangle(),
        shading,
        TexrectBlendRegisters::default(),
        &resident,
        &declared_accesses(key, &box_triangle(), Some(3)),
        NO_TEXTURE,
        None,
    )
    .expect("a flat triangle rasterizes");
    let bytes = completed.device_bytes().device_bytes();
    let interior = (0 * 8 + 3) * 2;
    assert_eq!([bytes[interior], bytes[interior + 1]], [0x00, 0x01]);
    assert_ne!([bytes[interior], bytes[interior + 1]], PRIM_RGBA16);
}

#[test]
fn a_sloped_triangle_writes_a_different_pixel_count_on_each_row() {
    // Major edge parked at x = 0, minor edge marching right one pixel per
    // scanline. Sample zero of pixel (y, y) lies exactly on the exclusive
    // right edge, so a non-AA draw writes columns 0..y.
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let sloped = triangle(true, 4 << 2, 4 << 2, 0, 0, 0, 0, 0, 0, 1 << 16);
    let bytes = run(key, &sloped, &resident, 4).expect("a sloped triangle rasterizes");
    for y in 0..4usize {
        let written = (0..8usize)
            .filter(|x| {
                let offset = (y * 8 + x) * 2;
                [bytes[offset], bytes[offset + 1]] == PRIM_RGBA16
            })
            .count();
        assert_eq!(written, y, "row {y}");
    }
}

/// **A pixel with ZERO coverage inside a declared run must keep the
/// resident's own byte.**
///
/// This exists because the mutant that removes the `coverage == 0` skip
/// SURVIVED the first draft of this file: the partially-covered case below
/// has coverage 4, not 0, so it never reached the arm. A declared run is
/// the UNION over a scanline's four subpixel sample rows, so a sloped edge
/// makes the run's first pixel uncovered on every sample row -- and painting
/// it would put the triangle's colour outside the triangle.
///
/// Hand-derived, from the wire fields alone:
///   xh = 147456 / 65536 = 2.25 px, dxhdy = 32768 / 65536 = +0.5 px/line.
///   Row 1's sample rows are y-eighths 9, 11, 13, 15, so the left edge sits
///   at 2.25 + 0.5 * 9/8 = 2.8125 on the topmost and further right below.
///   min_left = 2.8125 -> x0 = ceil(2.8125 - 7/8) = ceil(1.9375) = 2.
///   But pixel 2's two sample columns are 2.125 and 2.625, and BOTH are
///   left of 2.8125 on every one of the four sample rows.
/// So pixel 2 is declared and has coverage 0.
#[test]
fn a_declared_pixel_with_no_subpixel_coverage_is_not_painted() {
    let key = key_at(16, 8);
    let resident = sentinel_resident(key);
    let sloped_left = triangle(true, 16, 8, 0, 786432, 0, 147456, 32768, 524288, 0);
    // The precondition, asserted rather than assumed: this pixel really is
    // inside the declared run and really has zero coverage.
    let rows = crate::raw_dpc::triangle_span::covered_rows(&sloped_left, 16, 8);
    let row = rows
        .iter()
        .find(|row| row.y == 1)
        .expect("row 1 is covered");
    assert_eq!((row.x0, row.x1), (2, 8), "row 1's declared run");
    assert_eq!(
        crate::raw_dpc::triangle_span::pixel_coverage(&sloped_left, 2, 1),
        0,
        "pixel (2,1) is declared but has no subpixel coverage"
    );

    let bytes = run(key, &sloped_left, &resident, rows.len()).expect("rasterizes");
    let at = |x: usize, y: usize| {
        let offset = (y * 16 + x) * 2;
        [bytes[offset], bytes[offset + 1]]
    };
    assert_eq!(
        at(2, 1),
        [0x5A, 0x5A],
        "a zero-coverage pixel inside a declared run must keep the resident's byte"
    );
    // Positive control: the next pixel along IS covered and IS painted, so
    // this test cannot pass by the raster doing nothing at all.
    assert_eq!(at(3, 1), PRIM_RGBA16);
}

#[test]
fn a_zero_coverage_pixel_inside_a_declared_run_keeps_the_residents_byte() {
    // Left edge at x = 4.5: pixel 4's sample column at 4.125 is outside and
    // 4.625 is inside. Coverage is 4 of 8, but sample zero is outside,
    // so the non-AA draw must preserve the resident bytes.
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let half = triangle(
        true,
        2 << 2,
        2 << 2,
        0,
        6 << 16,
        0,
        (4 << 16) | (1 << 15),
        0,
        6 << 16,
        0,
    );
    let bytes = run(key, &half, &resident, 2).expect("rasterizes");
    let at = |x: usize, y: usize| {
        let offset = (y * 8 + x) * 2;
        [bytes[offset], bytes[offset + 1]]
    };
    assert_eq!(at(4, 0), [0x5A, 0x5A], "sample zero is outside");
    assert_eq!(at(3, 0), [0x5A, 0x5A], "uncovered pixel keeps the resident");
    assert_eq!(at(5, 0), PRIM_RGBA16);
    assert_eq!(at(6, 0), [0x5A, 0x5A]);
}

// ---------------------------------------------------------------------------
// Refusals -- each an untouched target, never a half-drawn one
// ---------------------------------------------------------------------------

#[test]
fn a_row_count_disagreeing_with_the_journal_is_refused_by_name() {
    // The stale-digest guard. The rasterizer covers three rows; claiming the
    // journal declared four must refuse rather than draw three and let
    // `fill_completed_writes` digest a fourth from resident bytes.
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    assert!(matches!(
        run(key, &box_triangle(), &resident, 4),
        Err(
            TexrectExecutionError::TriangleRowCountDisagreesWithJournal {
                declared: 4,
                rasterized: 3
            }
        )
    ));
    // And the opposite direction, which is the one that actually reaches
    // guest memory: the journal declared fewer rows than the raster covers,
    // so the raster would write bytes nobody declared.
    assert!(matches!(
        run(key, &box_triangle(), &resident, 2),
        Err(
            TexrectExecutionError::TriangleRowCountDisagreesWithJournal {
                declared: 2,
                rasterized: 3
            }
        )
    ));
}

/// **The same number of rows over different geometry is still a
/// disagreement.**
///
/// The count check alone would pass a journal that declares three rows at
/// the wrong X ranges -- and `fill_completed_writes` would then digest those
/// wrong ranges from the buffer, putting the resident's untouched bytes into
/// guest RDRAM under a valid digest for pixels the triangle never covered.
///
/// Shifting one declared row two pixels left is exactly that shape: same
/// count, same target, different bytes.
#[test]
fn a_declared_row_at_the_wrong_range_is_refused_even_when_the_count_matches() {
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let mut declared = declared_accesses(key, &box_triangle(), None);
    assert_eq!(declared.len(), 3);
    // Row 1's real range is 0x400 + (1*8 + 2)*2 = 0x414 .. 0x41c. Shift it
    // two pixels (four bytes) left.
    let layout = layout();
    declared[1] = fn64_render_ir::ResourceAccess::try_new(
        fn64_render_ir::OperationId::new(1),
        fn64_render_ir::AccessMode::Write,
        fn64_render_ir::AccessPurpose::RenderTarget,
        fn64_render_ir::ResourceRegion::Rdram {
            resource: fn64_render_ir::RdramResource::ColorFramebuffer,
            range: layout.range(0x410, 0x418).unwrap(),
        },
    )
    .unwrap();
    let result = run_with(key, &box_triangle(), &resident, &declared);
    assert!(
        matches!(
            result,
            Err(
                TexrectExecutionError::TriangleRowRangeDisagreesWithJournal {
                    position: 1,
                    declared: (0x410, 8),
                    rasterized: (0x414, 8),
                }
            )
        ),
        "a shifted declared row must be refused by name, got {result:?}"
    );
}

#[test]
fn a_short_target_makes_the_row_counts_disagree_rather_than_clipping() {
    // The real-world shape of the guard: the decoder bounded its walk by
    // installed RDRAM and declared 3 rows; this target is only 2 scanlines
    // tall, so the raster covers 2. Clipping silently would leave the third
    // declared row digested from stale bytes.
    let key = key_at(8, 2);
    let resident = sentinel_resident(key);
    assert!(matches!(
        run(key, &box_triangle(), &resident, 3),
        Err(
            TexrectExecutionError::TriangleRowCountDisagreesWithJournal {
                declared: 3,
                rasterized: 2
            }
        )
    ));
}

#[test]
fn fill_and_copy_cycle_are_both_refused_by_name() {
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    for (bits, cycle) in [(3u32 << 20, CycleType::Fill), (2 << 20, CycleType::Copy)] {
        let candidate = registry.begin_candidate(key).unwrap();
        let result = execute_raw_triangle(
            &candidate,
            OtherMode::from_wire(bits, 0),
            &box_triangle(),
            flat_shading(),
            TexrectBlendRegisters::default(),
            &resident,
            &declared_accesses(key, &box_triangle(), Some(3)),
            NO_TEXTURE,
            None,
        );
        assert!(
            matches!(
                result,
                Err(TexrectExecutionError::UnsupportedCycleType { cycle_type })
                    if cycle_type == cycle
            ),
            "{cycle:?} must be refused by name, got {result:?}"
        );
    }
}

#[test]
fn a_resident_buffer_of_the_wrong_length_is_refused_before_any_pixel() {
    let key = key_at(8, 4);
    let short = vec![0x5A; 8 * 4 * 2 - 2];
    assert!(matches!(
        run(key, &box_triangle(), &short, 3),
        Err(TexrectExecutionError::Target(
            TargetError::CompletedByteLengthMismatch { .. }
        ))
    ));
}

#[test]
fn a_refused_triangle_leaves_the_target_untouched() {
    // Every refusal above must be an untouched target, not a half-drawn one.
    // The only observable proof is that no `CompletedColorTargetWrite`
    // exists at all -- the executor builds its output buffer only after
    // every admission has passed, so an `Err` return cannot carry bytes.
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    assert!(run(key, &box_triangle(), &resident, 99).is_err());
    // The resident the caller still holds is byte-for-byte what it was.
    assert_eq!(resident, sentinel_resident(key));
}

// ---------------------------------------------------------------------------
// The claimed rectangle, which `admit_completed_initialization` reads
// ---------------------------------------------------------------------------

#[test]
fn the_claimed_rectangle_is_the_bounding_box_of_the_covered_rows() {
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let completed = execute_raw_triangle(
        &candidate,
        one_cycle_other_mode(),
        &box_triangle(),
        flat_shading(),
        TexrectBlendRegisters::default(),
        &resident,
        &declared_accesses(key, &box_triangle(), Some(3)),
        NO_TEXTURE,
        None,
    )
    .unwrap();
    let rectangle = completed.rectangle();
    assert_eq!(
        (
            rectangle.x(),
            rectangle.y(),
            rectangle.width(),
            rectangle.height()
        ),
        (2, 0, 4, 3),
        "x 2..6 over rows 0..3"
    );
}

// ---------------------------------------------------------------------------
// Shade plane interpolation
// ---------------------------------------------------------------------------

/// `(Zero - Zero) * Zero + Shade` in the second bitfield slice: the combined
/// colour IS the interpolated shade colour, verbatim.
///
/// Slot indices: colour A/B/C at their own out-of-table `Zero` (8/8/16) and
/// D = 4, which is `Shade` in `colorInputD`'s shared common table; alpha
/// A/B/C at `Zero` (7) and D = 4, `Shade` in `alphaInputABD`.
fn shade_passthrough_program() -> CombineParams {
    let (low, high) = crate::wire_words::passthrough_combine(crate::wire_words::D_SLOT_SHADE);
    CombineParams::from_wire(low, high)
}

/// Builds one SHADED (opcode 0x0c) triangle: the box triangle's edges plus
/// eight shade coefficient words carrying the four RGBA planes.
///
/// The shade block's wire layout is NOT eight consecutive Q16.16 values --
/// each coefficient's high 16 bits live in the block's first half and its
/// low 16 bits sixteen bytes later. As sixteen u32 halves (half `n` is byte
/// `4n`):
///   half  0,1  colour integer  (R:G, B:A)
///   half  2,3  d/dx    integer
///   half  4..7 unused by this fixture
///   half  8,9  colour fraction
///   half 10,11 d/dx    fraction
///   half 12,13 d/de    integer   (byte 32)
///   half 14,15 d/de    fraction? -- no: d/de fraction is byte 48, which is
///              half 12 of the SECOND 32 bytes. The block is 64 bytes = 16
///              halves, so byte 48 IS half 12. Recomputed below from the
///              byte offsets directly rather than from this list.
///
/// Byte offsets, from the RDP command summary and matched against
/// `fn64-render-reference`'s `decode_rdp_shade_coefficients`:
///   colour (0, 16)  d/dx (8, 24)  d/de (32, 48)  d/dy (40, 56)
fn shaded_triangle(red: (i32, i32, i32)) -> RawTriangle {
    let (base, dcdx, dcde) = red;
    // Only the R component is driven; G/B/A stay zero.
    let halves = crate::wire_words::coefficient_halves(
        [base, 0, 0, 0],
        [dcdx, 0, 0, 0],
        [dcde, 0, 0, 0],
        [0, 0, 0, 0],
    );

    let mut bytes = crate::wire_words::EdgeWords {
        lft: true,
        yl: crate::wire_words::line(3),
        ym: crate::wire_words::line(3),
        yh: 0,
        xl: crate::wire_words::px(6),
        xh: crate::wire_words::px(2),
        xm: crate::wire_words::px(6),
        ..crate::wire_words::EdgeWords::zeroed()
    }
    .bytes(crate::wire_words::RAW_TRIANGLE_SHADE);
    for half in halves {
        bytes.extend_from_slice(&half.to_be_bytes());
    }
    RawTriangle::decode(crate::wire_words::RAW_TRIANGLE_SHADE, &bytes)
        .expect("a shaded triangle is 32 + 64 bytes")
}

fn shaded_shading() -> TexrectShading {
    TexrectShading::new(
        shade_passthrough_program(),
        Color4::from_wire(ENV_WIRE),
        PrimColor::from_wire(PRIM_LOD_W0, PRIM_WIRE),
    )
}

fn run_shaded(
    key: ColorTargetKey,
    triangle: &RawTriangle,
    resident: &[u8],
) -> Result<Vec<u8>, TexrectExecutionError> {
    let declared = declared_accesses(key, triangle, None);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let completed = execute_raw_triangle(
        &candidate,
        one_cycle_other_mode(),
        triangle,
        shaded_shading(),
        TexrectBlendRegisters::default(),
        resident,
        &declared,
        NO_TEXTURE,
        None,
    )?;
    Ok(completed.device_bytes().device_bytes().to_vec())
}

/// **A shaded triangle's colour varies ACROSS the triangle, per pixel.**
///
/// The whole point of the shade rung, and the one assertion a constant-colour
/// implementation cannot pass.
///
/// Hand-derived, from the wire and the plane arithmetic alone. With
/// `dcdx = 32 << 16` (+32 red per pixel of X), `base = 0`, `dcde = 0`:
///
/// `attribute_sample` takes the FIRST covered subsample -- Y offset 1/8,
/// X offset 1/8 -- so for pixel x on any row:
///   sample_x      = (8x + 1)/8 px, and the major edge is parked at 2.0 px
///   edge_delta_x  = (8x + 1)/8 - 2  px
///   red           = 0 + 0 + 32 * edge_delta_x
/// giving  x=2 -> 32 * 0.125  =  4
///         x=3 -> 32 * 1.125  = 36
///         x=4 -> 32 * 2.125  = 68
///         x=5 -> 32 * 3.125  = 100
/// and the same four values on every row, because `dcde` is zero.
///
/// RGBA16 packs red >> 3 into bits 15:11 with G = B = 0, and the alpha bit
/// SET. The alpha bit is 1 even though the alpha shade plane is zero: with
/// blending disabled (`FORCE_BL` and `AA_EN` both clear at other_mode 0),
/// `blend_fragment`'s last-cycle bypass sets `final_alpha = 1.0` unless the
/// cycle's P input is the framebuffer -- the RDP's own behaviour, and the
/// same reason the flat fixture's 0x87D1 carries a set low bit.
///   4   >> 3 = 0  -> 0x0001
///   36  >> 3 = 4  -> 0x2001
///   68  >> 3 = 8  -> 0x4001
///   100 >> 3 = 12 -> 0x6001
#[test]
fn a_shaded_triangles_colour_is_interpolated_across_its_pixels() {
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let triangle = shaded_triangle((0, 32 << 16, 0));
    let bytes = run_shaded(key, &triangle, &resident).expect("a shaded triangle rasterizes");
    let at = |x: usize, y: usize| {
        let offset = (y * 8 + x) * 2;
        u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
    };
    for y in 0..3usize {
        assert_eq!(at(2, y), 0x0001, "row {y}, x=2");
        assert_eq!(at(3, y), 0x2001, "row {y}, x=3");
        assert_eq!(at(4, y), 0x4001, "row {y}, x=4");
        assert_eq!(at(5, y), 0x6001, "row {y}, x=5");
    }
    // Four DISTINCT values across the span: a constant-colour implementation
    // produces one, and this is the assertion it fails.
    let across: std::collections::BTreeSet<u16> = (2..6).map(|x| at(x, 0)).collect();
    assert_eq!(across.len(), 4, "the shade colour must vary across X");
    // Outside the triangle the resident survives, as ever.
    assert_eq!(at(1, 0), 0x5A5A);
    assert_eq!(at(6, 0), 0x5A5A);
}

/// The along-edge derivative is evaluated too, not just d/dx.
///
/// With `dcde = 8 << 16` and `dcdx = 0`, red depends only on the sample's Y
/// distance below the triangle's high origin, in EIGHTHS:
///   red = 8 * (8y + 1) / 8 = 8y + 1
/// giving 1, 9, 17 on rows 0, 1, 2 -- constant across each row.
/// and the alpha bit set, as above:
///   1  >> 3 = 0 -> 0x0001
///   9  >> 3 = 1 -> 0x0801
///   17 >> 3 = 2 -> 0x1001
#[test]
fn the_along_edge_derivative_varies_the_shade_colour_down_the_triangle() {
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let triangle = shaded_triangle((0, 0, 8 << 16));
    let bytes = run_shaded(key, &triangle, &resident).expect("rasterizes");
    let at = |x: usize, y: usize| {
        let offset = (y * 8 + x) * 2;
        u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
    };
    for x in 2..6usize {
        assert_eq!(at(x, 0), 0x0001, "row 0, x={x}");
        assert_eq!(at(x, 1), 0x0801, "row 1, x={x}");
        assert_eq!(at(x, 2), 0x1001, "row 2, x={x}");
    }
    let down: std::collections::BTreeSet<u16> = (0..3).map(|y| at(3, y)).collect();
    assert_eq!(down.len(), 3, "the shade colour must vary down Y");
}

/// An UNSHADED triangle whose program reads `Shade` combines against zero.
///
/// The command carries no shade coefficient words, the same as a texture
/// rectangle, so it reads `base_inputs`' zero shade instead of refusing.
#[test]
fn an_unshaded_triangle_reading_shade_draws_zero() {
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let bytes = run_shaded(key, &box_triangle(), &resident)
        .expect("an unshaded triangle reading Shade draws");
    let at = |x: usize, y: usize| {
        let offset = (y * 8 + x) * 2;
        u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
    };
    for x in 2..6usize {
        assert_eq!(at(x, 0) >> 1, 0, "zero shade has zero RGB at x={x}");
    }
    assert_eq!(at(1, 0), 0x5A5A);
    assert_eq!(at(6, 0), 0x5A5A);
}

/// **An untextured triangle whose program reads `Texel0` is refused.**
///
/// The gap this closes: `combine_one_texel` is handed `[0; 4]` as the texel
/// because an untextured triangle has none, and `ADMITTED_COLOR_INPUTS`
/// admits `Texel0` for the texrect path that shares the table -- so a
/// program selecting it would have combined against a fabricated zero. That
/// is the silent substitution every other refusal in this executor exists to
/// prevent, and it was reachable.
///
/// The production plan never hands this executor such a triangle: it gives an
/// untextured triangle that samples a tile zero texture coefficients first
/// (`RawTriangle::with_zero_texture_coefficients`). This guard covers callers
/// that skip the plan.
///
/// Program: `(Zero - Zero) * Zero + Texel0`. `Texel0 = 1` in `colorInputD`'s
/// shared common table and in `alphaInputABD`.
#[test]
fn an_untextured_triangle_reading_texel0_is_refused() {
    let key = key_at(8, 4);
    let resident = sentinel_resident(key);
    let declared = declared_accesses(key, &box_triangle(), None);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let (ca, cb, cc, cd) = (8u32, 8u32, 16u32, 1u32);
    let (aa, ab, ac, ad) = (7u32, 7u32, 7u32, 1u32);
    let low = (ca << 5) | cc;
    let high = (cb << 24) | (cd << 6) | (aa << 21) | (ab << 3) | (ac << 18) | ad;
    let result = execute_raw_triangle(
        &candidate,
        one_cycle_other_mode(),
        &box_triangle(),
        TexrectShading::new(
            CombineParams::from_wire(low, high),
            Color4::from_wire(ENV_WIRE),
            PrimColor::from_wire(PRIM_LOD_W0, PRIM_WIRE),
        ),
        TexrectBlendRegisters::default(),
        &resident,
        &declared,
        NO_TEXTURE,
        None,
    );
    assert!(
        matches!(
            result,
            Err(TexrectExecutionError::UnsupportedColorInput { .. })
        ),
        "an untextured triangle reading Texel0 must refuse, got {result:?}"
    );
}

/// A TEXTURED (opcode 0x0a) twin of [`box_triangle`]: identical edges, plus
/// eight zeroed texture coefficient words. Decoded through the REAL decoder,
/// so the flag bits come from the opcode rather than being asserted.
fn textured_box_triangle() -> RawTriangle {
    let w0 = (1u32 << 23) | ((3u32 << 2) & 0xffff);
    let w1 = ((3u32 << 2) << 16) | 0;
    let mut bytes = Vec::with_capacity(64);
    for word in [w0, w1, (6u32 << 16), 0, (2u32 << 16), 0, (6u32 << 16), 0] {
        bytes.extend_from_slice(&word.to_be_bytes());
    }
    // Eight coefficient words = sixteen u32 halves, all zero. The VALUES do
    // not matter here: this fixture exists to carry the texture FLAG.
    bytes.extend(core::iter::repeat_n(0u8, 64));
    RawTriangle::decode(0x0a, &bytes).expect("a textured triangle is 96 bytes")
}

/// **The opcode/binding equality guard, exercised at the only level that can
/// reach it.**
///
/// `execute_scheduled_raw_triangle` builds the binding FROM `flags().
/// textured()`, so the production caller cannot present a mismatch and no
/// end-to-end fixture can reach this arm -- a mutant disabling the guard
/// survived the entire suite until this test existed.
///
/// The guard is still worth keeping rather than deleting: it is what stops a
/// future caller from combining a textured triangle against a fabricated zero
/// texel, which would be a silently wrong picture rather than a refusal --
/// the defect class this crate has already shipped once.
#[test]
fn a_textured_triangle_without_a_tmem_binding_is_refused_by_name() {
    let triangle = textured_box_triangle();
    assert!(
        triangle.flags().textured(),
        "the fixture must actually carry the texture flag for this test to mean anything"
    );
    let key = key_at(8, 4);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let declared = declared_accesses(key, &triangle, Some(3));
    // Combine: (0 - 0) * 0 + TEX0 in cycle 1 (OneCycle reads the second slice: d1 = 1 = TEX0).
    let texel0_shading = TexrectShading::new(
        CombineParams::from_wire(0x00FF_FFFF, 0xFFFF_FC41),
        Color4::from_wire(0),
        PrimColor::from_wire(0, 0),
    );
    let result = execute_raw_triangle(
        &candidate,
        one_cycle_other_mode(),
        &triangle,
        texel0_shading,
        TexrectBlendRegisters::default(),
        &vec![0u8; (8 * 4 * 2) as usize],
        &declared,
        NO_TEXTURE,
        None,
    );
    assert!(
        matches!(
            result,
            Err(
                TexrectExecutionError::TriangleTextureBindingDisagreesWithOpcode {
                    opcode_textured: true,
                    binding_present: false,
                }
            )
        ),
        "a textured triangle with no TMEM binding must refuse by name, got {result:?}"
    );
}

// ---------------------------------------------------------------------------
// Z-buffer: the depth compare decides which of two overlapping draws survives
// ---------------------------------------------------------------------------

/// A one-cycle `OtherMode` carrying the three Z fields: `G_ZS_PRIM`
/// (`primitive_depth_source`, low bit 2), `Z_CMP` (low bit 4), `Z_UPD`
/// (low bit 5). Every other post-combiner stage stays at identity, exactly
/// like [`one_cycle_other_mode`].
fn z_prim_other_mode(compare: bool, update: bool) -> OtherMode {
    let mut low = 1 << 2; // G_MDSFT_ZSRCSEL = G_ZS_PRIM
    if compare {
        low |= 1 << 4;
    }
    if update {
        low |= 1 << 5;
    }
    OtherMode::from_wire(0, low)
}

/// Run one z-wired flat box triangle against a shared depth accumulator,
/// returning the produced colour bytes. `prim_z` is the 15-bit primitive
/// depth (`G_ZS_PRIM`); the depth cells persist across calls, so a sequence
/// of calls composes exactly as `stage_color_commands` composes a packet.
fn run_z(
    key: ColorTargetKey,
    resident: &[u8],
    compare: bool,
    update: bool,
    prim_z: u16,
    cells: &mut [DepthCell],
) -> Vec<u8> {
    let triangle = box_triangle();
    let declared = declared_accesses(key, &triangle, Some(3));
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let other_mode = z_prim_other_mode(compare, update);
    let completed = execute_raw_triangle(
        &candidate,
        other_mode,
        &triangle,
        flat_shading(),
        TexrectBlendRegisters::default(),
        resident,
        &declared,
        NO_TEXTURE,
        Some(RawTriangleDepth {
            cells: if other_mode.depth_update_enabled() {
                DepthCells::ReadWrite(cells)
            } else {
                DepthCells::ReadOnly(cells)
            },
            compare: other_mode.depth_compare_enabled(),
            mode: other_mode.depth_mode(),
            source_is_primitive: other_mode.primitive_depth_source(),
            prim_depth: Some(crate::state::PrimDepth::from_wire(u32::from(prim_z) << 16)),
        }),
    )
    .expect("a z-wired flat triangle rasterizes");
    completed.device_bytes().device_bytes().to_vec()
}

/// The RGBA16 byte pair at pixel (x, y) of an 8-wide target.
fn pixel_at(bytes: &[u8], x: u32, y: u32) -> [u8; 2] {
    let index = (y as usize * 8 + x as usize) * 2;
    [bytes[index], bytes[index + 1]]
}

#[test]
fn z_compare_nearer_wins_and_farther_loses_over_a_committed_depth() {
    // 8x4 RGBA16; the box triangle covers x 2..6 on rows 0..3.
    let key = key_at(8, 4);
    let mut cells = vec![DepthCell::ZERO; key.extent().pixels() as usize];

    // Seed the covered pixels' depth to a FAR value with Z_CMP OFF on the
    // first draw so it unconditionally paints and, with Z_UPD ON, commits
    // that far depth -- establishing a non-trivial memory Z the compare
    // below actually has to beat. `prim_z = 0x4000` gives a working Z of
    // `0x4000 << 3 = 0x20000`.
    let first = run_z(
        key,
        &sentinel_resident(key),
        false,
        true,
        0x4000,
        &mut cells,
    );
    assert_eq!(
        pixel_at(&first, 3, 1),
        PRIM_RGBA16,
        "the compare-disabled first draw must paint the box"
    );

    // A strictly NEARER second draw (smaller Z) under Z_CMP must WIN: it is
    // in front of the committed far depth, so its colour is written this
    // pass. Compose against the first draw's own output, exactly as the
    // schedule threads the accumulator.
    let nearer = run_z(key, &first, true, true, 0x0800, &mut cells);
    assert_eq!(
        pixel_at(&nearer, 3, 1),
        PRIM_RGBA16,
        "a strictly nearer z-compared draw must pass and paint the box"
    );

    // A FARTHER (larger Z) draw under Z_CMP over the now-nearer committed
    // depth must LOSE at every covered pixel: the fragment is not strictly in
    // front, so the pixel keeps whatever colour it already had. A fresh
    // sentinel resident makes "kept the resident" distinguishable from
    // "painted the primitive".
    let farther_resident = vec![0x5Au8; key.extent().pixels() as usize * 2];
    let farther = run_z(key, &farther_resident, true, true, 0x7000, &mut cells);
    assert_eq!(
        pixel_at(&farther, 3, 1),
        [0x5A, 0x5A],
        "a farther z-compared draw must be rejected, leaving the resident byte"
    );
    assert_ne!(
        pixel_at(&farther, 3, 1),
        PRIM_RGBA16,
        "the farther draw must NOT have painted the primitive colour"
    );
}

#[test]
fn z_compare_against_a_zeroed_z_image_rejects_every_fragment() {
    // Against a freshly-bound (zeroed) z-image (working Z 0, stored deltaZ
    // exponent 0 -> decoded delta 1):
    // - Any positive prim_z (even 0x0001 -> working Z 8) fails ZMODE_OPA
    //   `relations.nearer` (`8 - 1 <= 0` is false) and keeps the resident byte.
    // - `prim_z = 0x0000` (working Z 0) ties memory Z 0: non-wrapping
    //   ZMODE_OPA (`IM_RD=0`) passes via `relations.nearer` (`0 <= 0`, matching
    //   `fn64-render-reference::depth::mode_passes`), whereas wrapping
    //   ZMODE_OPA (`IM_RD=1` on a full-coverage pixel) tightens to strict
    //   `relations.in_front` (`0 < 0` is false) and rejects even `prim_z = 0`.
    let key = key_at(8, 4);
    let mut cells = vec![DepthCell::ZERO; key.extent().pixels() as usize];
    let resident = sentinel_resident(key);
    let positive_z = run_z(key, &resident, true, true, 0x0001, &mut cells);
    assert_eq!(
        pixel_at(&positive_z, 3, 1),
        [0x5A, 0x5A],
        "positive prim_z against a zeroed z-image must reject and keep the resident byte"
    );

    let triangle = box_triangle();
    let declared = declared_accesses(key, &triangle, Some(3));
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    // ZMODE_OPA + G_ZS_PRIM + Z_CMP + Z_UPD + IM_RD (bit 6): full coverage wraps -> strict in_front.
    let im_rd_mode = OtherMode::from_wire(0, (1 << 2) | (1 << 4) | (1 << 5) | (1 << 6));
    let wrapped_zero = execute_raw_triangle(
        &candidate,
        im_rd_mode,
        &triangle,
        flat_shading(),
        TexrectBlendRegisters::default(),
        &resident,
        &declared,
        NO_TEXTURE,
        Some(RawTriangleDepth {
            cells: if im_rd_mode.depth_update_enabled() {
                DepthCells::ReadWrite(&mut cells)
            } else {
                DepthCells::ReadOnly(&cells)
            },
            compare: im_rd_mode.depth_compare_enabled(),
            mode: im_rd_mode.depth_mode(),
            source_is_primitive: im_rd_mode.primitive_depth_source(),
            prim_depth: Some(crate::state::PrimDepth::from_wire(0)),
        }),
    )
    .expect("a z-wired flat triangle rasterizes")
    .device_bytes()
    .device_bytes()
    .to_vec();
    assert_eq!(
        pixel_at(&wrapped_zero, 3, 1),
        [0x5A, 0x5A],
        "IM_RD-wrapping ZMODE_OPA with prim_z=0 against a zeroed z-image must reject via strict in_front"
    );
}

/// One prim-depth box draw against memory Z 0x10000 under `z_mode` (bits
/// 11:10) plus `extra` other-mode-low bits, with `G_ZS_PRIM`, `Z_CMP` and
/// `Z_UPD` set. Returns the colour bytes.
fn zmode_box_draw(
    z_mode: u32,
    extra: u32,
    prim_alpha: u32,
    blend: TexrectBlendRegisters,
    prim_depth: u32,
) -> Vec<u8> {
    let key = key_at(8, 4);
    let triangle = box_triangle();
    let declared = declared_accesses(key, &triangle, Some(3));
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let mut cells = vec![DepthCell::image(0x10000, 0); key.extent().pixels() as usize];
    let resident = sentinel_resident(key);
    let mode = OtherMode::from_wire(0, (z_mode << 10) | (1 << 2) | (1 << 4) | (1 << 5) | extra);
    execute_raw_triangle(
        &candidate,
        mode,
        &triangle,
        TexrectShading::new(
            flat_primitive_program(),
            Color4::from_wire(ENV_WIRE),
            PrimColor::from_wire(PRIM_LOD_W0, (PRIM_WIRE & !0xff) | prim_alpha),
        ),
        blend,
        &resident,
        &declared,
        NO_TEXTURE,
        Some(RawTriangleDepth {
            cells: DepthCells::ReadWrite(&mut cells),
            compare: true,
            mode: mode.depth_mode(),
            source_is_primitive: true,
            prim_depth: Some(crate::state::PrimDepth::from_wire(prim_depth)),
        }),
    )
    .expect("a ZMODE_INTER draw completes")
    .device_bytes()
    .device_bytes()
    .to_vec()
}

/// Working Z 0xfff8 with DeltaZ 16 against memory 0x10000: in front and
/// within DeltaZ, so `farther` holds.
const FRONT_AND_FARTHER: u32 = (0x1fff << 16) | 0x10;
/// Working Z 0x8000: in front, not `farther`.
const CLEARLY_FRONT: u32 = 0x1000 << 16;
/// Working Z 0x18000: behind memory.
const BEHIND: u32 = 0x3000 << 16;
const ZMODE_OPA: u32 = 0;
const ZMODE_INTER: u32 = 1;
const IM_RD: u32 = 1 << 6;

#[test]
fn coverage_alpha_before_depth_changes_the_opaque_tie_and_survives_dither() {
    let key = key_at(8, 4);
    let triangle = box_triangle();
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    // Full mask + four memory samples wraps. Alpha 128 reduces eight samples
    // to four, so a depth tie passes exactly at the non-wrapping boundary.
    let draw = |extra| {
        let mode = OtherMode::from_wire(0xf0, IM_RD | (1 << 2) | (1 << 4) | extra);
        let mut coverage = ColorCoverageState::unknown(key.extent());
        let cells = vec![DepthCell::image(0x10000, 0); 32];
        for i in 0..32 {
            coverage.set_exact(i, crate::Coverage::new(4));
        }
        execute_raw_triangle_with_coverage(
            &candidate,
            mode,
            &triangle,
            flat_shading(),
            TexrectBlendRegisters::default(),
            sentinel_resident(key),
            &declared_accesses(key, &triangle, Some(3)),
            NO_TEXTURE,
            Some(RawTriangleDepth {
                cells: DepthCells::ReadOnly(&cells),
                compare: true,
                mode: mode.depth_mode(),
                source_is_primitive: true,
                prim_depth: Some(crate::state::PrimDepth::from_wire(0x2000 << 16)),
            }),
            coverage,
        )
        .unwrap()
    };
    let unscaled = draw(0);
    let scaled = draw(1 << 12);
    let dithered = draw((1 << 12) | (1 << 13) | 3);
    let noise = crate::targets::FragmentNoise::seeded(0).salted(candidate.generation().get());
    let mut passes = 0;
    for y in 0..3 {
        for x in 2..6 {
            let pixel = |draw: &CompletedColorTargetWrite| pixel_at(draw.device_bytes().device_bytes(), x, y);
            assert_eq!(pixel(&unscaled), [0x5a; 2]);
            assert_eq!(pixel(&scaled), [0x87, 0xd0]);
            assert_eq!(scaled.coverage().exact((8 * y + x) as usize), Some(crate::Coverage::new(4)));
            let pass = noise.byte(x, y) <= 128;
            passes += usize::from(pass);
            assert_eq!(pixel(&dithered), if pass { pixel(&scaled) } else { [0x5a; 2] });
        }
    }
    assert!((1..12).contains(&passes));
}

#[test]
fn alpha_compare_dither_rejection_preserves_depth_without_a_sidecar() {
    let key = key_at(8, 4);
    let triangle = box_triangle();
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let mode = OtherMode::from_wire(0xf0, (1 << 2) | (1 << 5) | 3);
    let mut cells = vec![DepthCell::image(0x10000, 0); 32];
    let draw = execute_raw_triangle(
        &candidate,
        mode,
        &triangle,
        flat_shading(),
        TexrectBlendRegisters::default(),
        sentinel_resident(key),
        &declared_accesses(key, &triangle, Some(3)),
        NO_TEXTURE,
        Some(RawTriangleDepth {
            cells: DepthCells::ReadWrite(&mut cells),
            compare: false,
            mode: mode.depth_mode(),
            source_is_primitive: true,
            prim_depth: Some(crate::state::PrimDepth::from_wire(CLEARLY_FRONT)),
        }),
    )
    .unwrap();
    let mut writes = 0;
    for y in 0..3 {
        for x in 2..6 {
            let written = pixel_at(draw.device_bytes().device_bytes(), x, y) != [0x5a; 2];
            writes += usize::from(written);
            assert_eq!(cells[(8 * y + x) as usize].z, if written { 0x8000 } else { 0x10000 });
        }
    }
    assert!((1..12).contains(&writes));
}

#[test]
fn zmode_inter_wrap_writes_front_and_farther_without_the_coverage_adjustment() {
    // paraLLEl-RDP `depth_test.h` reaches its interpenetration coverage
    // adjustment on a wrapping, in-front, `farther` fragment; no public
    // source gives its arithmetic, so fn64 writes the fragment as the opaque
    // wrap rule does (strict in front, coverage unadjusted) and counts it
    // (docs/HARDWARE-AMBIGUITY.md entry 9). With `IM_RD` clear memory
    // coverage reads as 8, so every covered pixel wraps; with it set, the
    // box interior's full coverage wraps too.
    let blend = TexrectBlendRegisters::default;
    for image_read in [0, IM_RD] {
        for depth in [FRONT_AND_FARTHER, CLEARLY_FRONT, BEHIND] {
            let inter = zmode_box_draw(ZMODE_INTER, image_read, 0xff, blend(), depth);
            let opaque = zmode_box_draw(ZMODE_OPA, image_read, 0xff, blend(), depth);
            assert_eq!(inter, opaque, "image_read {image_read:#x}, depth {depth:#x}");
            let written = pixel_at(&inter, 3, 1) != [0x5A, 0x5A];
            assert_eq!(written, depth != BEHIND, "image_read {image_read:#x}, depth {depth:#x}");
        }
    }
}

#[test]
fn zmode_inter_front_and_farther_fragment_discarded_by_coverage_alpha_stays_discarded() {
    // `CVG_X_ALPHA` with combined alpha 0 leaves no coverage, and hardware
    // discards that fragment before the depth test (paraLLEl-RDP
    // `shading.h:338-350`). Alpha 0x80 keeps coverage 4, which still wraps
    // memory coverage 8 and is written.
    // AA_EN (1 << 3) + CVG_X_ALPHA (1 << 12), IM_RD and FORCE_BL clear.
    let aa = (1 << 3) | (1 << 12);
    let blend = TexrectBlendRegisters::default;
    let discarded = zmode_box_draw(ZMODE_INTER, aa, 0, blend(), FRONT_AND_FARTHER);
    assert_eq!(pixel_at(&discarded, 3, 1), [0x5A, 0x5A]);
    let written = zmode_box_draw(ZMODE_INTER, aa, 0x80, blend(), FRONT_AND_FARTHER);
    assert_ne!(pixel_at(&written, 3, 1), [0x5A, 0x5A]);
}

#[test]
fn zmode_inter_wrap_fragment_failing_the_alpha_compare_is_discarded() {
    // An in-front, `farther` fragment whose alpha fails `G_AC_THRESHOLD`
    // (1) is discarded whatever `IM_RD` is.
    // Blend color alpha 0xff: primitive alpha 0x80 fails the compare.
    let blend = || TexrectBlendRegisters::new(Color4::from_wire(0xff), Color4::from_wire(0));
    for image_read in [0, IM_RD] {
        let out = zmode_box_draw(ZMODE_INTER, 1 | image_read, 0x80, blend(), FRONT_AND_FARTHER);
        assert_eq!(pixel_at(&out, 3, 1), [0x5A, 0x5A], "image_read {image_read:#x}");
    }
}

const INTER_CENSUS_CHILD: &str = "FN64_POWER_ON_CENSUS_CHILD";

/// Child half of `an_unadjusted_interpenetration_counts_one_diag_per_fragment`
/// (the census is process-global, so it runs alone in its own process).
#[test]
fn unadjusted_interpenetration_census_child() {
    if !crate::diag_env::diag_env_present(INTER_CENSUS_CHILD) {
        return;
    }
    fn64_diag::arm();
    let blend = TexrectBlendRegisters::default;
    let out = zmode_box_draw(ZMODE_INTER, 0, 0xff, blend(), FRONT_AND_FARTHER);
    let written = (0..4u32)
        .flat_map(|y| (0..8u32).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel_at(&out, x, y) != [0x5A, 0x5A])
        .count();
    zmode_box_draw(ZMODE_INTER, 0, 0xff, blend(), CLEARLY_FRONT);
    zmode_box_draw(ZMODE_OPA, 0, 0xff, blend(), FRONT_AND_FARTHER);
    println!("\nWRITTEN {written}");
    for entry in fn64_diag::snapshot() {
        if entry.kind == fn64_diag::Kind::Unmodeled {
            println!("\nCENSUS {:?} {} {}", entry.kind, entry.id, entry.count);
        }
    }
}

/// Each written front-and-`farther` `ZMODE_INTER` fragment counts one
/// `Unmodeled` diag; a clearly-front one, or the same draw in `ZMODE_OPA`,
/// counts nothing.
#[test]
fn an_unadjusted_interpenetration_counts_one_diag_per_fragment() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "targets::raw_triangle::tests::unadjusted_interpenetration_census_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(INTER_CENSUS_CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let written: usize = stdout
        .lines()
        .find_map(|line| line.strip_prefix("WRITTEN "))
        .expect("child reports written pixels")
        .parse()
        .unwrap();
    assert!(written > 0, "{stdout}");
    let rows: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split_once("CENSUS ").map(|(_, row)| row))
        .collect();
    assert_eq!(
        rows,
        [format!("Unmodeled rdp.zmode_inter_cvg_unadjusted {written}")]
    );
}

// ---------------------------------------------------------------------------
// Deterministic per-pixel raster microbenchmark (Task 6 kill-evidence lever)
// ---------------------------------------------------------------------------
//
// `raster_triangle` is a pure CPU function over a `TmemByteSource` -- no wgpu
// device, no window -- so its per-pixel cost is measurable headlessly and
// deterministically, isolated from GPU/compositor/window noise. This is the
// lever Task 6 uses to prove (or refute) that stepping the texture S/T/W
// planes incrementally reduces ns-per-textured-pixel.
//
// `#[ignore]` so it never runs in the normal suite (it is a timing loop, not
// an assertion). Run it explicitly:
//
//     cargo test -p fn64-render-wgpu --lib --release \
//       texture_plane_raster_microbench -- --ignored --nocapture
//
// It draws one large shaded+textured+perspective triangle (opcode 0x0e, the
// only opcode WM2000 issues) over a fixed, known covered-pixel count, with
// long horizontal runs so the step-vs-full branch is exercised on the common
// (run-continues) case. Reports total ns and ns/covered-pixel.

/// A trivial in-memory TMEM image: a 16x16 RGBA16 tile, every byte present.
struct BenchTmem {
    bytes: [u8; fn64_render_ir::TMEM_BYTES as usize],
    snapshot: crate::TmemSnapshotIdentity,
}

impl BenchTmem {
    fn new() -> Self {
        let mut bytes = [0u8; fn64_render_ir::TMEM_BYTES as usize];
        // A varied pattern so the sampler is not reading one constant word
        // (which a smart cache could shortcut); irrelevant to timing but
        // keeps the read honest.
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        Self {
            bytes,
            // Snapshot identity is draw-constant in production. Constructing
            // a fresh PhysicalTmemState here made the timing harness measure
            // one heap allocation per sampled pixel instead of the renderer.
            snapshot: crate::TmemByteSource::snapshot(
                &crate::PhysicalTmemState::try_new().unwrap(),
            ),
        }
    }

    /// [`Self::new`] with every RGBA5551 word's alpha bit forced on.
    ///
    /// `new`'s `i * 37 + 11` pattern is EVEN at every odd address, so every
    /// 16-bit word's bit 0 -- RGBA5551's alpha, whether the word is a direct
    /// texel or a TLUT entry -- is clear. Any program whose fragment
    /// coverage or blend weight derives from the texel alpha therefore sees
    /// alpha 0 at every pixel. That silently made
    /// `coverage_fog_specialization_matches_generic_bytes_for_both_exact_modes`
    /// write ZERO bytes (its coverage is
    /// `Coverage::FULL.times_alpha(combined_alpha)`, and a zero count returns
    /// without writing), and made
    /// `fog_noise_specialization_matches_generic_full_frame_ten_times`'s
    /// source-over terminal weight the source at 0, so its framebuffer was
    /// the destination unchanged (follow-up 5.1b).
    ///
    /// This variant leaves the five-bit RGB fields of every word alone and
    /// sets only bit 0, so the sampled colours still vary per texel.
    fn with_opaque_alpha() -> Self {
        let mut tmem = Self::new();
        for address in (0..fn64_render_ir::TMEM_BYTES as usize).step_by(2) {
            tmem.bytes[address + 1] |= 1;
        }
        tmem
    }

    #[cfg(feature = "host-gpu-tests")]
    fn projection(&self) -> crate::TmemGpuProjection {
        let mut projection = crate::TmemGpuProjection {
            bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
            validity_words: [0; crate::tmem::TMEM_VALIDITY_WORDS],
        };
        projection.bytes[..self.bytes.len()].copy_from_slice(&self.bytes);
        for address in 0..self.bytes.len() {
            projection.validity_words[address / 32] |= 1 << (address % 32);
        }
        projection
    }
}

impl crate::TmemByteSource for BenchTmem {
    fn snapshot(&self) -> crate::TmemSnapshotIdentity {
        self.snapshot
    }
    fn valid_byte(&self, address: u16) -> Option<u8> {
        self.bytes.get(address as usize).copied()
    }
}

fn bench_tile_binding() -> super::TexrectTileBinding {
    super::TexrectTileBinding::try_from_neutral(
        fn64_render::NeutralTileDescriptor {
            format: fn64_render::NeutralImageFormat::Rgba,
            size: fn64_render::NeutralPixelSize::Bits16,
            // 16 texels * 2 bytes = 32 bytes = 4 TMEM words per row.
            line_words: 4,
            tmem_word_address: 0,
            palette: 0,
            s_mode: fn64_render::NeutralTileAddressMode::default(),
            mask_s: 0,
            shift_s: 0,
            t_mode: fn64_render::NeutralTileAddressMode::default(),
            mask_t: 0,
            shift_t: 0,
        },
        fn64_render::NeutralTileSize {
            low_s: 0,
            low_t: 0,
            high_s: 60,
            high_t: 60,
        },
    )
    .unwrap()
}

fn coverage_fog_tile_binding() -> super::TexrectTileBinding {
    super::TexrectTileBinding::try_from_neutral(
        fn64_render::NeutralTileDescriptor {
            format: fn64_render::NeutralImageFormat::ColorIndex,
            size: fn64_render::NeutralPixelSize::Bits4,
            line_words: 8,
            tmem_word_address: 0,
            palette: 0,
            s_mode: fn64_render::NeutralTileAddressMode::default(),
            mask_s: 7,
            shift_s: 0,
            t_mode: fn64_render::NeutralTileAddressMode {
                mirror: true,
                clamp: false,
            },
            mask_t: 5,
            shift_t: 0,
        },
        fn64_render::NeutralTileSize {
            low_s: 0,
            low_t: 0,
            high_s: 508,
            high_t: 124,
        },
    )
    .unwrap()
}

/// The shaded+textured (0x0e) triangle the microbench rasterizes.
///
/// A big axis-aligned-ish box: `width` px wide, `rows` tall, left-major, with
/// non-trivial shade planes (so the shade path runs) and non-trivial S/T/W
/// planes (so the texture path -- the one this change touches -- runs). Small
/// slopes are deliberately AVOIDED on the horizontal so runs stay long and
/// the step branch dominates, matching WM2000's spans.
fn bench_textured_triangle(width: f64, rows: i16) -> RawTriangle {
    bench_textured_triangle_with_origin(width, rows, 0)
}

fn bench_textured_triangle_with_origin(
    width: f64,
    rows: i16,
    origin_raw_s10_5: i32,
) -> RawTriangle {
    bench_textured_triangle_at(2.0, width, rows, origin_raw_s10_5)
}

fn bench_textured_triangle_at(
    left: f64,
    width: f64,
    rows: i16,
    origin_raw_s10_5: i32,
) -> RawTriangle {
    use crate::rdp_harness::Tri;
    // Plane values chosen so S/T stay inside the 16x16 tile across the whole
    // triangle (clamped addressing keeps them in range regardless), and W is
    // a large positive constant so the perspective divide is well-defined.
    let s = [origin_raw_s10_5 << 16, 0, 0, 0];
    let t = [origin_raw_s10_5 << 16, 0, 0, 0];
    // dS/dx and dT/dx nonzero so texel coordinates actually advance per pixel
    // -- the whole point is to step them.
    // Non-multiples of 32 are deliberate: after the perspective scale they
    // produce fractional S10.5 coordinates. That distinguishes the CPU
    // executor's point sampler from the three-nearest filter and prevents a
    // filter-selection regression from hiding behind texel-aligned inputs.
    let sdx = [(3 << 10) + 17, 0, 0, 0];
    let tdx = [0, (5 << 10) + 11, 0, 0];
    let sde = [1 << 8, 2 << 8, 0, 0];
    let sdy = [1 << 6, 1 << 6, 0, 0];
    // texture_planes wants [S, T, W, unused] arrays; pack per-array.
    let tex_value = [s[0], t[0], 1 << 20, 0];
    let tex_dx = [sdx[0], tdx[1], 0, 0];
    let tex_de = [sde[0], sde[1], 0, 0];
    let tex_dy = [sdy[0], sdy[1], 0, 0];

    let tri = Tri::flat()
        .left_major()
        .edges(left, left + width)
        .rows(0..rows)
        .shade(
            [0x20, 0x40, 0x60, 0xFF],
            [0x1 << 16, 0x1 << 16, 0x1 << 16, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
        )
        .texture_planes(tex_value, tex_dx, tex_de, tex_dy);
    let words = tri.words();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for word in words {
        bytes.extend_from_slice(&word.to_be_bytes());
    }
    RawTriangle::decode(0x0e, &bytes).expect("a shaded+textured triangle decodes")
}

#[test]
fn coverage_fog_specialization_admission_is_closed_over_every_required_predicate() {
    let admit =
        |format, combine_low, combine_high, mode_high, mode_low, evaluation, shaded, textured| {
            CoverageFogRgba16Program::try_admit(
                format,
                CombineParams::from_wire(combine_low, combine_high),
                OtherMode::from_wire(mode_high, mode_low),
                evaluation,
                shaded,
                textured,
            )
            .is_some()
        };
    for mode_high in [0x0018_ac8f, 0x0018_acff, 0x0018_acef] {
        assert!(admit(
            ColorTargetFormat::Rgba16,
            0xfc15_fea3,
            0xf00f_f23f,
            mode_high,
            0x0f0a_7008,
            TexrectCombinerEvaluation::TwoCycle,
            true,
            true,
        ));
    }
    let valid = (
        ColorTargetFormat::Rgba16,
        0xfc15_fea3,
        0xf00f_f23f,
        0x0018_ac8f,
        0x0f0a_7008,
        TexrectCombinerEvaluation::TwoCycle,
        true,
        true,
    );
    assert!(!admit(
        ColorTargetFormat::Rgba32,
        valid.1,
        valid.2,
        valid.3,
        valid.4,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1 ^ 1,
        valid.2,
        valid.3,
        valid.4,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2 ^ 1,
        valid.3,
        valid.4,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2,
        valid.3 ^ 1,
        valid.4,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2,
        valid.3,
        valid.4 ^ 1,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2,
        valid.3,
        valid.4,
        TexrectCombinerEvaluation::OneCycle,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0, valid.1, valid.2, valid.3, valid.4, valid.5, false, valid.7
    ));
    assert!(!admit(
        valid.0, valid.1, valid.2, valid.3, valid.4, valid.5, valid.6, false
    ));
}

#[test]
fn full_coverage_specialization_admission_is_closed_over_every_required_predicate() {
    let admit = |format, combine_low, combine_high, mode_high, mode_low, evaluation, textured| {
        FullCoverageRgba16Program::try_admit(
            format,
            CombineParams::from_wire(combine_low, combine_high),
            OtherMode::from_wire(mode_high, mode_low),
            evaluation,
            textured,
        )
        .is_some()
    };
    let valid = (
        ColorTargetFormat::Rgba16,
        0xfc30_9661,
        0x552e_ff7f,
        0x0008_ecef,
        0x0050_4240,
        TexrectCombinerEvaluation::OneCycle,
        true,
    );
    assert!(admit(
        valid.0, valid.1, valid.2, valid.3, valid.4, valid.5, valid.6
    ));
    assert!(!admit(
        ColorTargetFormat::Rgba32,
        valid.1,
        valid.2,
        valid.3,
        valid.4,
        valid.5,
        valid.6
    ));
    for index in 1..=4 {
        let mut words = [valid.1, valid.2, valid.3, valid.4];
        words[index - 1] ^= 1;
        assert!(!admit(
            valid.0, words[0], words[1], words[2], words[3], valid.5, valid.6
        ));
    }
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2,
        valid.3,
        valid.4,
        TexrectCombinerEvaluation::TwoCycle,
        valid.6
    ));
    assert!(!admit(
        valid.0, valid.1, valid.2, valid.3, valid.4, valid.5, false
    ));
}

const OPAQUE_STRIP_RESIDENT_COUNTS: [u8; 4] = [2, 3, 1, 4];
const SHADE_ALPHA_COMBINE: CombineParams = CombineParams::from_wire(0xfc15_fe2b, 0xffff_f3f9);
const SHADE_ALPHA_MODE: OtherMode = OtherMode::from_wire(0x0008_acff, 0x0f0a_7008);

fn opaque_textured_strip(width: f64) -> RawTriangle {
    let words = crate::rdp_harness::Tri::flat()
        .left_major()
        .edges(2.0, 2.0 + width)
        .rows(0..1)
        .shade([255 << 16; 4], [0; 4], [0; 4], [0; 4])
        .texture_planes([0, 0, 1 << 20, 0], [0; 4], [0; 4], [0; 4])
        .words();
    let bytes = words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    RawTriangle::decode(0x0e, &bytes).unwrap()
}

fn opaque_shade_alpha_strips() -> [(RawTriangle, CompletedColorTargetWrite); 2] {
    let key = key_at(4, 1);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let mut tmem = BenchTmem::new();
    tmem.bytes.fill(0xff);

    let mut resident_coverage = ColorCoverageState::unknown(key.extent());
    for (pixel, count) in OPAQUE_STRIP_RESIDENT_COUNTS.into_iter().enumerate() {
        resident_coverage.set_exact(pixel, crate::Coverage::new(count));
    }

    [0.25, 0.5].map(|width| {
        let triangle = opaque_textured_strip(width);
        let draw = execute_raw_triangle_with_coverage(
            &candidate,
            SHADE_ALPHA_MODE,
            &triangle,
            TexrectShading::new(
                SHADE_ALPHA_COMBINE,
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0),
            ),
            TexrectBlendRegisters::default(),
            vec![0; 8],
            &declared_accesses(key, &triangle, None),
            Some(RawTriangleTexture {
                tile: bench_tile_binding(),
                tmem: &tmem,
                lut_mode: SHADE_ALPHA_MODE.texture_lut_mode(),
            }),
            None,
            resident_coverage.clone(),
        )
        .unwrap();
        (triangle, draw)
    })
}

#[test]
fn shade_alpha_tlut_program_requires_coverage_beyond_rgba16() {
    use crate::targets::{ComputeRasterAdmissionRefusal, ComputeRasterProgramKey};

    let key = key_at(4, 1);
    let combine = SHADE_ALPHA_COMBINE;
    let mode = SHADE_ALPHA_MODE;
    assert_eq!(
        ComputeRasterProgramKey::try_admit(key, combine, mode, true),
        Err(ComputeRasterAdmissionRefusal::ProgramBits([
            combine.low(),
            combine.high(),
            mode.high(),
            mode.low(),
        ]))
    );

    // A quarter-pixel strip covers two samples and a half-pixel strip four.
    // FORCE_BL with CVG_DST_CLAMP and IM_RD clear reads memory coverage as 8,
    // so both saturate and store white with full coverage.
    for (_, draw) in opaque_shade_alpha_strips() {
        assert_eq!(
            draw.device_bytes().device_bytes(),
            &[0, 0, 0, 0, 0xff, 0xff, 0, 0]
        );
        assert_eq!(draw.coverage().cells(), &[2, 3, 8, 4]);
    }
}

#[test]
fn framebuffer_wrap_color_requires_the_resident_hidden_coverage_count() {
    use crate::targets::{ComputeRasterAdmissionRefusal, ComputeRasterProgramKey};

    let combine = CombineParams::from_wire(0xfc51_96a3, 0x112c_fe7f);
    let mode = OtherMode::from_wire(0x0008_acef, 0x0050_41c8);
    let key = key_at(4, 1);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let mut tmem = BenchTmem::new();
    tmem.bytes.fill(0xff);
    let triangle = opaque_textured_strip(0.75);
    let declared = declared_accesses(key, &triangle, None);

    // The left three quarter-pixel columns cover six samples. Both resident
    // counts encode visible bit zero. Only the sum 6 + 4 carries past eight.
    for (memory_count, stored_count) in [(1, 7), (4, 2)] {
        let mut coverage = ColorCoverageState::unknown(key.extent());
        coverage.set_exact(2, crate::Coverage::new(memory_count));
        let draw = execute_raw_triangle_with_coverage(
            &candidate,
            mode,
            &triangle,
            TexrectShading::new(
                combine,
                Color4::from_wire(u32::MAX),
                PrimColor::from_wire(0, u32::MAX),
            ),
            TexrectBlendRegisters::default(),
            vec![0; 8],
            &declared,
            Some(RawTriangleTexture {
                tile: bench_tile_binding(),
                tmem: &tmem,
                lut_mode: mode.texture_lut_mode(),
            }),
            None,
            coverage,
        )
        .unwrap();
        assert_eq!(
            draw.coverage().exact(2),
            Some(crate::Coverage::new(stored_count))
        );
        assert_eq!(
            draw.device_bytes().device_bytes()[5] & 1,
            u8::from(stored_count > 4)
        );
    }

    let probe_key = ComputeRasterProgramKey::try_admit(key, combine, mode, true).unwrap();
    assert_eq!(
        probe_key.require_color_only_replacement(),
        Err(ComputeRasterAdmissionRefusal::PriorCoverageUnavailable([
            combine.low(),
            combine.high(),
            mode.high(),
            mode.low(),
        ]))
    );
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn required_host_opaque_shade_alpha_strip_coverage_matches_cpu() {
    let request = crate::UninitializedTrianglePipeline::new(crate::HeadlessBackend::AnyNative);
    let mut renderer = match pollster::block_on(request.request()).unwrap() {
        crate::TrianglePipelineDeviceOutcome::Ready(renderer) => renderer,
        crate::TrianglePipelineDeviceOutcome::NoAdapter(reason) => {
            panic!("required host GPU evidence unavailable: {reason:?}")
        }
    };
    let adapter = renderer.adapter_info();
    eprintln!(
        "strip coverage probe on {} ({:?})",
        adapter.name, adapter.backend
    );
    let strips = opaque_shade_alpha_strips();
    let triangles = strips
        .each_ref()
        .map(|(raw, _)| crate::ComputeCoverageTriangle::from_raw(*raw));
    let counts = renderer
        .compute_triangle_coverage(
            crate::TriangleTargetExtent {
                width: 4,
                height: 1,
            },
            &triangles,
        )
        .unwrap();
    assert_eq!(counts, [0, 0, 2, 0, 0, 0, 4, 0]);

    // Covered pixels store full coverage: FORCE_BL with CVG_DST_CLAMP and
    // IM_RD clear reads memory coverage as 8. Uncovered pixels retain their
    // seed.
    for ((_, draw), strip_counts) in strips.iter().zip(counts.chunks_exact(4)) {
        for (pixel, &geometric) in strip_counts.iter().enumerate() {
            let expected = if geometric == 0 {
                u32::from(OPAQUE_STRIP_RESIDENT_COUNTS[pixel])
            } else {
                8
            };
            assert_eq!(u32::from(draw.coverage().cells()[pixel]), expected);
        }
    }
}

#[test]
fn full_coverage_combiner_matches_generic_over_alpha_and_channel_boundaries() {
    let combine = CombineParams::from_wire(0xfc30_9661, 0x552e_ff7f);
    for texel_alpha in 0u16..=255 {
        for primitive_alpha in 0u16..=255 {
            let seed = u32::from(texel_alpha) * 257 + u32::from(primitive_alpha);
            let texel = [
                seed.wrapping_mul(17) as u8,
                seed.wrapping_mul(67).wrapping_add(7) as u8,
                seed.wrapping_mul(131).wrapping_add(31) as u8,
                texel_alpha as u8,
            ];
            let normalize = |bytes: [u8; 4]| bytes.map(|value| f32::from(value) / 255.0);
            let inputs = crate::CombinerInputs {
                tex_val0: [0.0; 4],
                tex_val1: [0.0; 4],
                prim_color: normalize([
                    seed.wrapping_mul(43).wrapping_add(1) as u8,
                    seed.wrapping_mul(97).wrapping_add(15) as u8,
                    seed.wrapping_mul(211).wrapping_add(63) as u8,
                    primitive_alpha as u8,
                ]),
                shade_color: normalize([3, 5, 7, seed.wrapping_mul(157) as u8]),
                env_color: normalize([
                    seed.wrapping_mul(29) as u8,
                    seed.wrapping_mul(73).wrapping_add(3) as u8,
                    seed.wrapping_mul(191).wrapping_add(5) as u8,
                    seed.wrapping_mul(11) as u8,
                ]),
                key_center: [0.0; 3],
                key_scale: [0.0; 3],
                lod_fraction: 0.0,
                prim_lod_frac: 0.0,
                noise: 0.0,
                k4: 0.0,
                k5: 0.0,
            };
            assert_eq!(
                combine_full_coverage(inputs, texel),
                combine_one_texel(combine, inputs, texel, TexrectCombinerEvaluation::OneCycle),
                "texel_alpha={texel_alpha} primitive_alpha={primitive_alpha}"
            );
        }
    }
}

#[test]
fn coverage_fog_specialization_matches_generic_at_every_alpha_pair_and_channel_boundaries() {
    let prepared =
        PreparedTwoCycleCombiner::new(CombineParams::from_wire(0xfc15_fea3, 0xf00f_f23f));
    for mode_high in [0x0018_ac8f, 0x0018_acff, 0x0018_acef] {
        let other_mode = OtherMode::from_wire(mode_high, 0x0f0a_7008);
        for texel_alpha in 0u16..=255 {
            for primitive_alpha in 0u16..=255 {
                let seed = u32::from(texel_alpha) * 257 + u32::from(primitive_alpha);
                let texel = [
                    seed.wrapping_mul(17) as u8,
                    seed.wrapping_mul(67).wrapping_add(7) as u8,
                    seed.wrapping_mul(131).wrapping_add(31) as u8,
                    texel_alpha as u8,
                ];
                let env = [
                    seed.wrapping_mul(29) as u8,
                    seed.wrapping_mul(73).wrapping_add(3) as u8,
                    seed.wrapping_mul(191).wrapping_add(5) as u8,
                    seed.wrapping_mul(11) as u8,
                ];
                let prim = [
                    seed.wrapping_mul(43).wrapping_add(1) as u8,
                    seed.wrapping_mul(97).wrapping_add(15) as u8,
                    seed.wrapping_mul(211).wrapping_add(63) as u8,
                    primitive_alpha as u8,
                ];
                let shade_alpha = seed.wrapping_mul(157).wrapping_add(127) as u8;
                let normalize = |bytes: [u8; 4]| bytes.map(|v| f32::from(v) / 255.0);
                let inputs = crate::CombinerInputs {
                    tex_val0: [0.0; 4],
                    tex_val1: [0.0; 4],
                    prim_color: normalize(prim),
                    shade_color: normalize([3, 5, 7, shade_alpha]),
                    env_color: normalize(env),
                    key_center: [0.0; 3],
                    key_scale: [0.0; 3],
                    lod_fraction: 0.0,
                    prim_lod_frac: 0.0,
                    noise: 0.0,
                    k4: 0.0,
                    k5: 0.0,
                };
                let specialized_combined = combine_fog_lerp(inputs, texel);
                let generic_combined =
                    combine_one_texel_prepared_two_cycle(prepared, inputs, texel);
                assert_eq!(
                    specialized_combined, generic_combined,
                    "combiner mismatch mode={mode_high:#010x} texel_alpha={texel_alpha} primitive_alpha={primitive_alpha}"
                );

                let resident = (seed as u16).wrapping_mul(0x9e37).to_be_bytes();
                let registers = TexrectBlendRegisters::new(
                    Color4::from_wire(seed.wrapping_mul(0x0101_0101)),
                    Color4::from_wire(seed.rotate_left(13)),
                );
                let mut specialized = resident;
                write_coverage_fog_rgba16(&mut specialized, specialized_combined);
                let generic = generic_coverage_fog_rgba16_oracle(
                    other_mode,
                    inputs,
                    texel,
                    registers,
                    resident,
                    seed & 7,
                    (seed >> 3) & 7,
                );
                assert_eq!(
                    specialized, generic,
                    "terminal-stage mismatch mode={mode_high:#010x} texel_alpha={texel_alpha} primitive_alpha={primitive_alpha}"
                );
            }
        }
    }
}

#[test]
fn coverage_fog_specialization_matches_generic_bytes_for_both_exact_modes() {
    let width = 80u32;
    let height = 64u32;
    let triangle = bench_textured_triangle(60.0, 48);
    let key = key_at(width, height);
    let declared = declared_accesses(key, &triangle, None);
    // `with_opaque_alpha`, not `new`: this program's fragment coverage is
    // `Coverage::FULL.times_alpha(texel_alpha * prim_alpha)`, and `new`'s
    // TMEM pattern leaves every RGBA5551 TLUT alpha bit clear, so the draw
    // wrote ZERO bytes and the differential below compared two untouched
    // copies of the resident (follow-up 5.1b -- see the oracle at the end of
    // this test for the measurement).
    let tmem = BenchTmem::with_opaque_alpha();
    let tile = coverage_fog_tile_binding();
    let materials = [
        (u32::MAX, 0x0000_00fe),
        (0x1020_3040, 0xc080_40a0),
        (0x7f01_fe80, 0x20e0_6088),
    ];

    for (mode_high, mode_name) in [
        (0x0018_ac8f, "pattern/noise"),
        (0x0018_acff, "disabled"),
        (0x0018_acef, "disabled/noise"),
    ] {
        for (material_index, &(environment, primitive)) in materials.iter().enumerate() {
            let mut resident = Vec::with_capacity((width * height * 2) as usize);
            for pixel in 0..width * height {
                let word = (pixel as u16)
                    .wrapping_mul(0x9e37)
                    .wrapping_add((material_index as u16) << 5);
                resident.extend_from_slice(&word.to_be_bytes());
            }
            let run_specialized = || {
                let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
                let candidate = registry.begin_candidate(key).unwrap();
                execute_raw_triangle(
                    &candidate,
                    OtherMode::from_wire(mode_high, 0x0f0a_7008),
                    &triangle,
                    TexrectShading::new(
                        CombineParams::from_wire(0xfc15_fea3, 0xf00f_f23f),
                        Color4::from_wire(environment),
                        PrimColor::from_wire(0, primitive),
                    ),
                    TexrectBlendRegisters::default(),
                    &resident,
                    &declared,
                    Some(RawTriangleTexture {
                        tile,
                        tmem: &tmem,
                        lut_mode: crate::TextureLutMode::Rgba16,
                    }),
                    None,
                )
                .unwrap()
                .device_bytes()
                .device_bytes()
                .to_vec()
            };
            let run_generic = || {
                let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
                let candidate = registry.begin_candidate(key).unwrap();
                execute_raw_triangle_generic_oracle(
                    &candidate,
                    OtherMode::from_wire(mode_high, 0x0f0a_7008),
                    &triangle,
                    TexrectShading::new(
                        CombineParams::from_wire(0xfc15_fea3, 0xf00f_f23f),
                        Color4::from_wire(environment),
                        PrimColor::from_wire(0, primitive),
                    ),
                    TexrectBlendRegisters::default(),
                    &resident,
                    &declared,
                    Some(RawTriangleTexture {
                        tile,
                        tmem: &tmem,
                        lut_mode: crate::TextureLutMode::Rgba16,
                    }),
                    None,
                )
                .unwrap()
                .device_bytes()
                .device_bytes()
                .to_vec()
            };
            for run in 1..=10 {
                let specialized = run_specialized();
                assert_eq!(
                    specialized,
                    run_generic(),
                    "{mode_name} material {material_index} differential run {run} must be byte-exact"
                );
                // Non-vacuity (follow-up 5.1b): without this, two untouched
                // copies of the resident satisfy the assertion above, which
                // is exactly what this test was doing before the TLUT fix.
                assert_ne!(
                    specialized, resident,
                    "{mode_name} material {material_index} run {run} must write pixels"
                );
                let changed = specialized
                    .iter()
                    .zip(resident.iter())
                    .filter(|(drawn, seeded)| drawn != seeded)
                    .count();
                assert!(
                    changed >= 60 * 48,
                    "{mode_name} material {material_index} run {run} changed only \
                     {changed} bytes; the 60x48 covered rectangle is the floor"
                );
            }
        }
    }

    // ------------------------------------------------------------------
    // Independent oracle (follow-up 5.1b).
    //
    // Everything above is lane-vs-lane: `execute_raw_triangle` and
    // `execute_raw_triangle_generic_oracle` share the plane walk, the
    // sampler, the combiner and the RGBA16 pack, so a drift in any shared
    // subexpression appears on both sides and cancels exactly. What follows
    // computes the expected pixel from the latched registers alone.
    //
    // **The loop above was measured VACUOUS, and this block is what found
    // it.** `write_alpha_weighted_rgba16_with_coverage` derives the fragment
    // coverage as `Coverage::FULL.times_alpha(combined[3])` and returns
    // WITHOUT writing when that is zero. This program's combined alpha is
    // `texel_alpha * prim_alpha`, and the texel alpha comes from bit 0 of
    // the RGBA5551 TLUT entry `coverage_fog_tile_binding` selects. `BenchTmem`
    // fills TMEM with `i * 37 + 11`, which is EVEN at every odd address, so
    // every palette entry's alpha bit is clear, every fragment's coverage is
    // zero, and the draw writes nothing at all. Measured over all three
    // materials and both admitted modes: 0 bytes of the 10240-byte target
    // differ from the seeded resident. The `assert_eq!` above was therefore
    // comparing two untouched copies of the resident -- exactly the failure
    // mode plan task 5.1 found on the stepping lane.
    //
    // The oracle below draws with a TLUT whose alpha bit is set, so pixels
    // are actually produced, and compares them to a value computed from the
    // latched registers alone.
    //
    // Combiner. This program's algebra (`combine_fog_lerp`) is
    //   first_rgb[c] = texel[c] * shade_alpha
    //   combined[c]  = (env[c] - first_rgb[c]) * prim[c] + first_rgb[c]
    // With `prim[c] == 1.0` the two `first_rgb[c]` terms cancel and
    // `combined[c] == env[c]` **for every pixel**, whatever the sampler
    // returned. `bench_textured_triangle` latches shade alpha 0xFF with a
    // zero alpha delta, so `shade_alpha` is exactly 1.0 and no other
    // register enters the RGB lane.
    //
    // Terminal. `write_coverage_fog_rgba16` packs
    //   (combined[0] >> 3) << 11 | (combined[1] >> 3) << 6 | (combined[2] >> 3) << 1
    // plus bit 2 of the stored coverage. With every TLUT alpha bit forced on,
    // the texel alpha is 0xFF and `prim_alpha` is 0xFF, so combined alpha is
    // 0xFF, `Coverage::FULL.times_alpha(0xFF)` is `(8 * 255 + 127) / 255` = 8,
    // `stored()` is 7, and bit 2 of 7 is 1.
    //
    // Environment 0x2F_57_9F_ff -> R = 0x2F, G = 0x57, B = 0x9F:
    //   R5 = 0x2F >> 3 = 5, G5 = 0x57 >> 3 = 10, B5 = 0x9F >> 3 = 19
    //   packed = (5 << 11) | (10 << 6) | (19 << 1) | 1 = 0x2AA7
    // **Each channel is chosen congruent to 7 mod 8 on purpose.** The RGBA16
    // pack truncates by `>> 3`, so a `+1` colour drift is invisible unless
    // the channel sits on a five-bit boundary: 0x2F + 1 = 0x30 moves R5 from
    // 5 to 6, and likewise for G and B. Measured: a shared `+1` red drift in
    // `Color4::normalized` (which BOTH lanes read their registers through, so
    // the differential above cannot see it) fails this assertion with
    // 0x2F/0x57/0x9F and survives it with 0x29/0x52/0x9C.
    const FLAT_ENVIRONMENT: u32 = 0x2f57_9fff;
    const FLAT_PRIMITIVE: u32 = 0xffff_ffff;
    const FLAT_RESIDENT_WORD: u16 = 0x5a5a;
    const FLAT_EXPECTED_WORD: u16 = (5 << 11) | (10 << 6) | (19 << 1) | 1;
    let mut resident = Vec::with_capacity((width * height * 2) as usize);
    for _ in 0..width * height {
        resident.extend_from_slice(&FLAT_RESIDENT_WORD.to_be_bytes());
    }
    for mode_high in [0x0018_ac8f, 0x0018_acff, 0x0018_acef] {
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let bytes = execute_raw_triangle(
            &candidate,
            OtherMode::from_wire(mode_high, 0x0f0a_7008),
            &triangle,
            TexrectShading::new(
                CombineParams::from_wire(0xfc15_fea3, 0xf00f_f23f),
                Color4::from_wire(FLAT_ENVIRONMENT),
                PrimColor::from_wire(0, FLAT_PRIMITIVE),
            ),
            TexrectBlendRegisters::default(),
            &resident,
            &declared,
            Some(RawTriangleTexture {
                tile,
                tmem: &tmem,
                lut_mode: crate::TextureLutMode::Rgba16,
            }),
            None,
        )
        .unwrap()
        .device_bytes()
        .device_bytes()
        .to_vec();

        // The triangle is `edges(2.0, 2.0 + 60.0).rows(0..48)`: columns
        // 2..62 on rows 0..48 of the 80x64 target.
        let mut covered = 0usize;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let offset = (y * width as usize + x) * 2;
                let drawn = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
                if y < 48 && (2..62).contains(&x) {
                    covered += 1;
                    assert_eq!(
                        drawn, FLAT_EXPECTED_WORD,
                        "mode {mode_high:#010x} pixel ({x},{y}) must hold the \
                         hand-computed environment colour"
                    );
                } else {
                    assert_eq!(
                        drawn, FLAT_RESIDENT_WORD,
                        "mode {mode_high:#010x} pixel ({x},{y}) is outside the triangle"
                    );
                }
            }
        }
        // Non-vacuity: the oracle cannot be satisfied by "nothing drawn".
        assert_ne!(
            bytes, resident,
            "the differential must actually write pixels"
        );
        assert_eq!(covered, 60 * 48, "the covered rectangle is 60x48 pixels");
    }
}

#[test]
#[ignore = "timing microbenchmark; run with --ignored --nocapture"]
fn coverage_fog_specialization_microbench() {
    let width = 320u32;
    let height = 240u32;
    let triangle = bench_textured_triangle(300.0, 220);
    let key = key_at(width, height);
    let declared = declared_accesses(key, &triangle, None);
    let resident = vec![0u8; (width * height * 2) as usize];
    let tmem = BenchTmem::new();
    let tile = coverage_fog_tile_binding();
    let shading = TexrectShading::new(
        CombineParams::from_wire(0xfc15_fea3, 0xf00f_f23f),
        Color4::from_wire(0x7f01_fe80),
        PrimColor::from_wire(0, 0x20e0_6088),
    );
    let run_specialized = || {
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let completed = execute_raw_triangle(
            &candidate,
            OtherMode::from_wire(0x0018_ac8f, 0x0f0a_7008),
            &triangle,
            shading.clone(),
            TexrectBlendRegisters::default(),
            &resident,
            &declared,
            Some(RawTriangleTexture {
                tile,
                tmem: &tmem,
                lut_mode: crate::TextureLutMode::Rgba16,
            }),
            None,
        )
        .unwrap();
        std::hint::black_box(completed.device_bytes().device_bytes().len());
    };
    let run_generic = || {
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let completed = execute_raw_triangle_generic_oracle(
            &candidate,
            OtherMode::from_wire(0x0018_ac8f, 0x0f0a_7008),
            &triangle,
            shading.clone(),
            TexrectBlendRegisters::default(),
            &resident,
            &declared,
            Some(RawTriangleTexture {
                tile,
                tmem: &tmem,
                lut_mode: crate::TextureLutMode::Rgba16,
            }),
            None,
        )
        .unwrap();
        std::hint::black_box(completed.device_bytes().device_bytes().len());
    };

    for _ in 0..8 {
        run_generic();
        run_specialized();
    }
    let mut generic = Vec::with_capacity(20);
    let mut specialized = Vec::with_capacity(20);
    for sample in 0..20 {
        let measure = |run: &dyn Fn(), samples: &mut Vec<u128>| {
            let start = std::time::Instant::now();
            for _ in 0..3 {
                run();
            }
            samples.push(start.elapsed().as_nanos());
        };
        if sample & 1 == 0 {
            measure(&run_generic, &mut generic);
            measure(&run_specialized, &mut specialized);
        } else {
            measure(&run_specialized, &mut specialized);
            measure(&run_generic, &mut generic);
        }
    }
    generic.sort_unstable();
    specialized.sort_unstable();
    let generic_median = generic[generic.len() / 2] as f64 / 3.0;
    let specialized_median = specialized[specialized.len() / 2] as f64 / 3.0;
    println!(
        "[coverage-fog-microbench] samples=20 calls_per_sample=3 generic_median_ns={generic_median:.0} specialized_median_ns={specialized_median:.0} speedup={:.3}x reduction={:.1}%",
        generic_median / specialized_median,
        100.0 * (generic_median - specialized_median) / generic_median,
    );
}

#[test]
fn fog_noise_specialization_admission_is_closed_over_every_required_predicate() {
    let admit =
        |format, combine_low, combine_high, mode_high, mode_low, evaluation, shaded, textured| {
            FogNoiseRgba16Program::try_admit(
                format,
                CombineParams::from_wire(combine_low, combine_high),
                OtherMode::from_wire(mode_high, mode_low),
                evaluation,
                shaded,
                textured,
            )
            .is_some()
        };
    let valid = (
        ColorTargetFormat::Rgba16,
        0xfc15_96a3,
        0xf0ff_fe38,
        0x0018_acef,
        0x0050_4240,
        TexrectCombinerEvaluation::TwoCycle,
        true,
        true,
    );
    assert!(admit(
        valid.0, valid.1, valid.2, valid.3, valid.4, valid.5, valid.6, valid.7
    ));
    assert!(!admit(
        ColorTargetFormat::Rgba32,
        valid.1,
        valid.2,
        valid.3,
        valid.4,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1 ^ 1,
        valid.2,
        valid.3,
        valid.4,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2 ^ 1,
        valid.3,
        valid.4,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2,
        valid.3 ^ 1,
        valid.4,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2,
        valid.3,
        valid.4 ^ 1,
        valid.5,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0,
        valid.1,
        valid.2,
        valid.3,
        valid.4,
        TexrectCombinerEvaluation::OneCycle,
        valid.6,
        valid.7
    ));
    assert!(!admit(
        valid.0, valid.1, valid.2, valid.3, valid.4, valid.5, false, valid.7
    ));
    assert!(!admit(
        valid.0, valid.1, valid.2, valid.3, valid.4, valid.5, valid.6, false
    ));
}

fn generic_fog_noise_terminal(combined: [u8; 4], resident: [u8; 2]) -> [u8; 2] {
    let other_mode = OtherMode::from_wire(0x0018_acef, 0x0050_4240);
    let registers = TexrectBlendRegisters::default();
    let state = registers.mode_state(other_mode);
    let stages = TexrectFragmentStages::try_new(other_mode, registers.blend_color()).unwrap();
    let mut output = resident;
    blend_and_write_pixel(
        ColorTargetFormat::Rgba16,
        &mut output,
        combined,
        state,
        stages,
        0,
        0,
    )
    .unwrap();
    output
}

fn generic_exact_coverage_terminal(
    other_mode: OtherMode,
    combined: [u8; 4],
    resident: [u8; 2],
    primitive_coverage: crate::Coverage,
    memory_coverage: crate::Coverage,
) -> ([u8; 2], crate::Coverage) {
    generic_exact_coverage_terminal_at(
        other_mode,
        combined,
        resident,
        primitive_coverage,
        memory_coverage,
        3,
        5,
    )
}

fn generic_exact_coverage_terminal_at(
    other_mode: OtherMode,
    combined: [u8; 4],
    resident: [u8; 2],
    primitive_coverage: crate::Coverage,
    memory_coverage: crate::Coverage,
    x: u32,
    y: u32,
) -> ([u8; 2], crate::Coverage) {
    let registers = TexrectBlendRegisters::default();
    let state = registers.mode_state(other_mode);
    let stages = TexrectFragmentStages::try_new(other_mode, registers.blend_color()).unwrap();
    let mut output = resident;
    let destination = blend_and_write_pixel_with_coverage(
        ColorTargetFormat::Rgba16,
        &mut output,
        combined,
        state,
        stages,
        x,
        y,
        primitive_coverage,
        memory_coverage,
    )
    .unwrap();
    (output, destination)
}

#[test]
fn coverage_fog_exact_coverage_terminal_matches_generic_domain() {
    for mode_high in [0x0018_ac8f, 0x0018_acff, 0x0018_acef] {
        let other_mode = OtherMode::from_wire(mode_high, 0x0f0a_7008);
        for alpha in 0u16..=255 {
            let combined = [
                alpha.wrapping_mul(17) as u8,
                alpha.wrapping_mul(67).wrapping_add(7) as u8,
                alpha.wrapping_mul(131).wrapping_add(31) as u8,
                alpha as u8,
            ];
            for primitive_count in 1..=8 {
                for memory_count in 1..=8 {
                    let primitive = crate::Coverage::new(primitive_count);
                    let memory = crate::Coverage::new(memory_count);
                    let resident_word = (u16::from(alpha) << 8)
                        | u16::from(primitive_count << 4)
                        | u16::from(memory_count);
                    let resident = ((resident_word & !1) | u16::from((memory.stored() >> 2) & 1))
                        .to_be_bytes();
                    let mut specialized = resident;
                    let specialized_coverage = write_alpha_weighted_rgba16_with_coverage(
                        &mut specialized,
                        combined,
                        primitive,
                        memory,
                    );
                    let (generic, generic_coverage) = generic_exact_coverage_terminal(
                        other_mode, combined, resident, primitive, memory,
                    );
                    assert_eq!(
                        (specialized, specialized_coverage),
                        (generic, generic_coverage),
                        "mode={mode_high:#010x} alpha={alpha} primitive={primitive_count} memory={memory_count}"
                    );
                }
            }
        }
    }
}

/// Pattern and Noise alpha dither are position-dependent, so the fixed-pixel
/// domain sweep above cannot alone show the closed terminal ignores them.
#[test]
fn coverage_fog_exact_coverage_terminal_ignores_alpha_dither_position() {
    for mode_high in [0x0018_ac8f, 0x0018_acef] {
        let other_mode = OtherMode::from_wire(mode_high, 0x0f0a_7008);
        for alpha in 0u16..=255 {
            let combined = [
                alpha.wrapping_mul(29) as u8,
                alpha.wrapping_mul(71).wrapping_add(9) as u8,
                alpha.wrapping_mul(137).wrapping_add(17) as u8,
                alpha as u8,
            ];
            for coverage_pair in 0u8..64 {
                let primitive = crate::Coverage::new(coverage_pair / 8 + 1);
                let memory = crate::Coverage::new(coverage_pair % 8 + 1);
                let resident_word = (u16::from(alpha) << 8) ^ (u16::from(coverage_pair) * 0x0101);
                let resident =
                    ((resident_word & !1) | u16::from((memory.stored() >> 2) & 1)).to_be_bytes();
                let mut specialized = resident;
                let specialized_coverage = write_alpha_weighted_rgba16_with_coverage(
                    &mut specialized,
                    combined,
                    primitive,
                    memory,
                );
                for y in 0..4 {
                    for x in 0..4 {
                        assert_eq!(
                            (specialized, specialized_coverage),
                            generic_exact_coverage_terminal_at(
                                other_mode, combined, resident, primitive, memory, x, y,
                            ),
                            "mode={mode_high:#010x} alpha={alpha} pair={coverage_pair} x={x} y={y}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn fog_noise_exact_coverage_terminal_matches_generic_domain() {
    let other_mode = OtherMode::from_wire(0x0018_acef, 0x0050_4240);
    for alpha in 0u16..=255 {
        let combined = [
            alpha.wrapping_mul(29).wrapping_add(3) as u8,
            alpha.wrapping_mul(73).wrapping_add(5) as u8,
            alpha.wrapping_mul(191).wrapping_add(11) as u8,
            alpha as u8,
        ];
        for primitive_count in 1..=8 {
            for memory_count in 1..=8 {
                let primitive = crate::Coverage::new(primitive_count);
                let memory = crate::Coverage::new(memory_count);
                let resident_word = (u16::from(alpha) << 8)
                    | u16::from(primitive_count << 4)
                    | u16::from(memory_count);
                let resident =
                    ((resident_word & !1) | u16::from((memory.stored() >> 2) & 1)).to_be_bytes();
                let mut specialized = resident;
                let specialized_coverage =
                    FogNoiseRgba16Program.write_rgba16_with_coverage(&mut specialized, combined);
                let (generic, generic_coverage) = generic_exact_coverage_terminal(
                    other_mode, combined, resident, primitive, memory,
                );
                assert_eq!(
                    (specialized, specialized_coverage),
                    (generic, generic_coverage),
                    "alpha={alpha} primitive={primitive_count} memory={memory_count}"
                );
            }
        }
    }
}

#[test]
fn full_coverage_exact_terminal_matches_generic_domain() {
    let other_mode = OtherMode::from_wire(0x0008_ecef, 0x0050_4240);
    for alpha in 0u16..=255 {
        let combined = [
            alpha.wrapping_mul(29).wrapping_add(3) as u8,
            alpha.wrapping_mul(73).wrapping_add(5) as u8,
            alpha.wrapping_mul(191).wrapping_add(11) as u8,
            alpha as u8,
        ];
        for primitive_count in 1..=8 {
            for memory_count in 1..=8 {
                let primitive = crate::Coverage::new(primitive_count);
                let memory = crate::Coverage::new(memory_count);
                let resident_word = (u16::from(alpha) << 8)
                    | u16::from(primitive_count << 4)
                    | u16::from(memory_count);
                let resident =
                    ((resident_word & !1) | u16::from((memory.stored() >> 2) & 1)).to_be_bytes();
                let mut specialized = resident;
                let specialized_coverage =
                    write_source_over_full_coverage_rgba16(&mut specialized, combined);
                let (generic, generic_coverage) = generic_exact_coverage_terminal(
                    other_mode, combined, resident, primitive, memory,
                );
                assert_eq!(
                    (specialized, specialized_coverage),
                    (generic, generic_coverage),
                    "alpha={alpha} primitive={primitive_count} memory={memory_count}"
                );
            }
        }
    }
}

#[test]
fn fog_noise_terminal_matches_noise_endpoint_and_generic_rgb_domain() {
    let other_mode = OtherMode::from_wire(0x0018_acef, 0x0050_4240);
    for alpha in 0u16..=255 {
        let alpha = alpha as u8;
        let five = alpha >> 3;
        let expected = (five << 3) | (five >> 2);
        assert_eq!(
            crate::alpha_compare::apply_alpha_dither(
                alpha,
                other_mode.alpha_dither(),
                other_mode.rgb_dither(),
                0,
                0,
                crate::alpha_compare::AlphaCompareNoise(7),
            ),
            expected,
            "alpha endpoint mismatch alpha={alpha}"
        );
    }

    for channel in 0..3 {
        for alpha_five in 0u16..=31 {
            for destination_five in 0u16..=31 {
                for source in 0u16..=255 {
                    let mut combined = [0u8; 4];
                    combined[channel] = source as u8;
                    combined[3] = (alpha_five << 3) as u8;
                    let shift = [11, 6, 1][channel];
                    for coverage_bit in 0u16..=1 {
                        let resident_word = (destination_five << shift) | coverage_bit;
                        let resident = resident_word.to_be_bytes();
                        let mut specialized = resident;
                        FogNoiseRgba16Program.write_rgba16(&mut specialized, combined);
                        assert_eq!(
                            specialized,
                            generic_fog_noise_terminal(combined, resident),
                            "terminal mismatch channel={channel} source={source} destination_five={destination_five} alpha_five={alpha_five} coverage_bit={coverage_bit}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn fog_noise_specialization_matches_generic_at_every_alpha_pair_and_channel_boundaries() {
    let prepared =
        PreparedTwoCycleCombiner::new(CombineParams::from_wire(0xfc15_96a3, 0xf0ff_fe38));
    for texel_alpha in 0u16..=255 {
        for primitive_alpha in 0u16..=255 {
            let seed = u32::from(texel_alpha) * 257 + u32::from(primitive_alpha);
            let texel = [
                seed.wrapping_mul(17) as u8,
                seed.wrapping_mul(67).wrapping_add(7) as u8,
                seed.wrapping_mul(131).wrapping_add(31) as u8,
                texel_alpha as u8,
            ];
            let normalize = |bytes: [u8; 4]| bytes.map(|v| f32::from(v) / 255.0);
            let inputs = crate::CombinerInputs {
                tex_val0: [0.0; 4],
                tex_val1: [0.0; 4],
                prim_color: normalize([
                    seed.wrapping_mul(43).wrapping_add(1) as u8,
                    seed.wrapping_mul(97).wrapping_add(15) as u8,
                    seed.wrapping_mul(211).wrapping_add(63) as u8,
                    primitive_alpha as u8,
                ]),
                shade_color: normalize([3, 5, 7, seed.wrapping_mul(157).wrapping_add(127) as u8]),
                env_color: normalize([
                    seed.wrapping_mul(29) as u8,
                    seed.wrapping_mul(73).wrapping_add(3) as u8,
                    seed.wrapping_mul(191).wrapping_add(5) as u8,
                    seed.wrapping_mul(11) as u8,
                ]),
                key_center: [0.0; 3],
                key_scale: [0.0; 3],
                lod_fraction: 0.0,
                prim_lod_frac: 0.0,
                noise: 0.0,
                k4: 0.0,
                k5: 0.0,
            };
            assert_eq!(
                combine_fog_lerp(inputs, texel),
                combine_one_texel_prepared_two_cycle(prepared, inputs, texel),
                "combiner mismatch texel_alpha={texel_alpha} primitive_alpha={primitive_alpha}"
            );
        }
    }
}

#[derive(Clone, Copy)]
enum RasterDifferentialLane {
    Specialized,
    GenericOracle,
    GenericTerminalOracle,
}

#[test]
fn fog_noise_specialization_matches_generic_full_frame_ten_times() {
    let width = 80u32;
    let height = 64u32;
    let triangle = bench_textured_triangle(60.0, 48);
    let key = key_at(width, height);
    let declared = declared_accesses(key, &triangle, None);
    // `with_opaque_alpha`, not `new`: this program's terminal is a
    // source-over composite weighted by the combined alpha, and that alpha
    // is `texel_alpha * prim_alpha`. `new`'s TMEM pattern leaves every
    // RGBA5551 word's alpha bit clear, so the source weight was 0 at every
    // pixel and the framebuffer came back as the destination unchanged --
    // the specialization's colour output was never observed (follow-up
    // 5.1b; see the oracle at the end of this test).
    let tmem = BenchTmem::with_opaque_alpha();
    let tile = bench_tile_binding();
    for (material_index, &(environment, primitive)) in [
        (u32::MAX, 0x0000_00fe),
        (0x1020_3040, 0xc080_40a0),
        (0x7f01_fe80, 0x20e0_6088),
    ]
    .iter()
    .enumerate()
    {
        let mut resident = Vec::with_capacity((width * height * 2) as usize);
        for pixel in 0..width * height {
            let word = (pixel as u16)
                .wrapping_mul(0x9e37)
                .wrapping_add((material_index as u16) << 5);
            resident.extend_from_slice(&word.to_be_bytes());
        }
        let run = |lane| {
            let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
            let candidate = registry.begin_candidate(key).unwrap();
            let shading = TexrectShading::new(
                CombineParams::from_wire(0xfc15_96a3, 0xf0ff_fe38),
                Color4::from_wire(environment),
                PrimColor::from_wire(0, primitive),
            );
            let texture = Some(RawTriangleTexture {
                tile,
                tmem: &tmem,
                lut_mode: crate::TextureLutMode::Disabled,
            });
            let completed = match lane {
                RasterDifferentialLane::GenericOracle => execute_raw_triangle_generic_oracle(
                    &candidate,
                    OtherMode::from_wire(0x0018_acef, 0x0050_4240),
                    &triangle,
                    shading,
                    TexrectBlendRegisters::default(),
                    &resident,
                    &declared,
                    texture,
                    None,
                ),
                RasterDifferentialLane::Specialized => execute_raw_triangle(
                    &candidate,
                    OtherMode::from_wire(0x0018_acef, 0x0050_4240),
                    &triangle,
                    shading,
                    TexrectBlendRegisters::default(),
                    &resident,
                    &declared,
                    texture,
                    None,
                ),
                RasterDifferentialLane::GenericTerminalOracle => {
                    execute_raw_triangle_fog_noise_generic_terminal_oracle(
                        &candidate,
                        OtherMode::from_wire(0x0018_acef, 0x0050_4240),
                        &triangle,
                        shading,
                        TexrectBlendRegisters::default(),
                        &resident,
                        &declared,
                        texture,
                        None,
                    )
                }
            }
            .unwrap();
            completed.device_bytes().device_bytes().to_vec()
        };
        for differential_run in 1..=10 {
            let specialized = run(RasterDifferentialLane::Specialized);
            assert_eq!(
                specialized,
                run(RasterDifferentialLane::GenericOracle),
                "material {material_index} differential run {differential_run}"
            );
            // Non-vacuity (follow-up 5.1b): two untouched copies of the
            // resident satisfy the assertion above. The sibling
            // coverage-fog differential in this file was measured doing
            // exactly that, so this guard is not hypothetical.
            assert_ne!(
                specialized, resident,
                "material {material_index} run {differential_run} must write pixels"
            );
            // A byte-count floor is the wrong shape for a source-over
            // terminal: a blended channel can land back on the resident's
            // byte. The exact property instead: this program's terminal
            // stores `CVG_DST_FULL`, whose packed bit 0 is unconditionally
            // 1, so EVERY pixel of the 60x48 covered rectangle
            // (`edges(2.0, 2.0 + 60.0).rows(0..48)`) must come back with
            // bit 0 set. A draw that wrote nothing leaves the resident's own
            // bit 0, which is clear wherever `pixel * 0x9e37` is even.
            let written = (0..48usize)
                .flat_map(|y| (2..62usize).map(move |x| (x, y)))
                .filter(|&(x, y)| specialized[(y * width as usize + x) * 2 + 1] & 1 == 1)
                .count();
            assert_eq!(
                written,
                60 * 48,
                "material {material_index} run {differential_run}: only {written} of the \
                 2880 covered pixels carry the terminal's CVG_DST_FULL bit"
            );
            // The third arm this enum declares was constructed but never
            // compared (follow-up 5.1b): it isolates the closed terminal
            // from the closed combiner, so a defect confined to
            // `write_source_over_full_coverage_rgba16` shows here even when
            // the two arms above agree.
            assert_eq!(
                run(RasterDifferentialLane::Specialized),
                run(RasterDifferentialLane::GenericTerminalOracle),
                "material {material_index} generic-terminal run {differential_run}"
            );
        }
    }

    // ------------------------------------------------------------------
    // Independent oracle (follow-up 5.1b).
    //
    // Everything above is lane-vs-lane over one rasterizer, so a drift in a
    // shared subexpression cancels. What follows computes the expected
    // pixel from the latched registers alone.
    //
    // Two register choices make the whole pipeline texture-independent.
    //
    // 1. Combiner. This program's algebra (`combine_fog_lerp`) is
    //      first_rgb[c] = texel[c] * shade_alpha
    //      combined[c]  = (env[c] - first_rgb[c]) * prim[c] + first_rgb[c]
    //    With `prim[c] == 1.0` the `first_rgb[c]` terms cancel and
    //    `combined[c] == env[c]` for every pixel, whatever the sampler
    //    returned. `bench_textured_triangle` latches shade alpha 0xFF with a
    //    zero alpha delta, so `shade_alpha` is exactly 1.0.
    //
    // 2. Terminal. `write_source_over_full_coverage_rgba16` computes, per
    //    channel, `(source * a + expand5(dest5) * (255 - a) + 127) / 255`
    //    where `a = expand5(combined_alpha >> 3)` -- the one quantity that
    //    still depends on the sampled texel alpha. Seeding the resident so
    //    that `expand5(dest5) == source` collapses that to
    //    `(source * 255 + 127) / 255 == source` (127 < 255, so the rounding
    //    term never carries), which is independent of `a`.
    //
    // Concretely, with `expand5(f) = (f << 3) | (f >> 2)`:
    //    f = 28 -> 0xE7,  f = 29 -> 0xEF,  f = 30 -> 0xF7
    // so environment 0xE7_EF_F7_ff and resident word
    //    (28 << 11) | (29 << 6) | (30 << 1) = 0xE77C
    // give `source == expand5(dest5)` on all three channels. The terminal
    // stores `CVG_DST_FULL`, whose packed bit 0 is always 1, so the expected
    // word is 0xE77C | 1 = 0xE77D.
    //
    // **`f >= 28` is chosen on purpose**: `expand5(f)`'s low three bits are
    // `f >> 2`, so only `f >= 28` puts the expanded channel at 7 mod 8, which
    // is what makes a `+1` colour drift cross the RGBA16 pack's `>> 3`
    // truncation and show up here. Measured: a shared `+1` red drift in
    // `Color4::normalized` (which BOTH lanes read their registers through, so
    // the differential above cannot see it) fails this assertion with
    // f = 28/29/30 and survives it with f = 5/10/19. `f = 31` is avoided
    // because 0xFF + 1 would saturate rather than move the field.
    const FLAT_ENVIRONMENT: u32 = 0xe7ef_f7ff;
    const FLAT_PRIMITIVE: u32 = 0xffff_ffff;
    const FLAT_RESIDENT_WORD: u16 = (28 << 11) | (29 << 6) | (30 << 1);
    const FLAT_EXPECTED_WORD: u16 = FLAT_RESIDENT_WORD | 1;
    let mut resident = Vec::with_capacity((width * height * 2) as usize);
    for _ in 0..width * height {
        resident.extend_from_slice(&FLAT_RESIDENT_WORD.to_be_bytes());
    }
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let bytes = execute_raw_triangle(
        &candidate,
        OtherMode::from_wire(0x0018_acef, 0x0050_4240),
        &triangle,
        TexrectShading::new(
            CombineParams::from_wire(0xfc15_96a3, 0xf0ff_fe38),
            Color4::from_wire(FLAT_ENVIRONMENT),
            PrimColor::from_wire(0, FLAT_PRIMITIVE),
        ),
        TexrectBlendRegisters::default(),
        &resident,
        &declared,
        Some(RawTriangleTexture {
            tile,
            tmem: &tmem,
            lut_mode: crate::TextureLutMode::Disabled,
        }),
        None,
    )
    .unwrap()
    .device_bytes()
    .device_bytes()
    .to_vec();

    // The triangle is `edges(2.0, 2.0 + 60.0).rows(0..48)`: columns 2..62 on
    // rows 0..48 of the 80x64 target.
    let mut covered = 0usize;
    for y in 0..height as usize {
        for x in 0..width as usize {
            let offset = (y * width as usize + x) * 2;
            let drawn = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
            if y < 48 && (2..62).contains(&x) {
                covered += 1;
                assert_eq!(
                    drawn, FLAT_EXPECTED_WORD,
                    "pixel ({x},{y}) must hold the hand-computed source-over value"
                );
            } else {
                assert_eq!(
                    drawn, FLAT_RESIDENT_WORD,
                    "pixel ({x},{y}) is outside the triangle"
                );
            }
        }
    }
    // Non-vacuity: the resident's bit 0 is clear and the expected word's is
    // set, so a draw that wrote nothing fails the loop above; these state it
    // directly and pin the changed-pixel floor.
    assert_ne!(
        bytes, resident,
        "the differential must actually write pixels"
    );
    assert_eq!(covered, 60 * 48, "the covered rectangle is 60x48 pixels");
}

#[test]
#[ignore = "timing microbenchmark; run with --ignored --nocapture"]
fn fog_noise_specialization_microbench() {
    let width = 320u32;
    let height = 240u32;
    let triangle = bench_textured_triangle(300.0, 220);
    let key = key_at(width, height);
    let declared = declared_accesses(key, &triangle, None);
    let resident = vec![0u8; (width * height * 2) as usize];
    let tmem = BenchTmem::new();
    let tile = bench_tile_binding();
    let shading = TexrectShading::new(
        CombineParams::from_wire(0xfc15_96a3, 0xf0ff_fe38),
        Color4::from_wire(0x7f01_fe80),
        PrimColor::from_wire(0, 0x20e0_6088),
    );
    let run = |lane| {
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        let texture = Some(RawTriangleTexture {
            tile,
            tmem: &tmem,
            lut_mode: crate::TextureLutMode::Disabled,
        });
        let completed = match lane {
            RasterDifferentialLane::GenericOracle => execute_raw_triangle_generic_oracle(
                &candidate,
                OtherMode::from_wire(0x0018_acef, 0x0050_4240),
                &triangle,
                shading.clone(),
                TexrectBlendRegisters::default(),
                &resident,
                &declared,
                texture,
                None,
            ),
            RasterDifferentialLane::Specialized => execute_raw_triangle(
                &candidate,
                OtherMode::from_wire(0x0018_acef, 0x0050_4240),
                &triangle,
                shading.clone(),
                TexrectBlendRegisters::default(),
                &resident,
                &declared,
                texture,
                None,
            ),
            RasterDifferentialLane::GenericTerminalOracle => {
                execute_raw_triangle_fog_noise_generic_terminal_oracle(
                    &candidate,
                    OtherMode::from_wire(0x0018_acef, 0x0050_4240),
                    &triangle,
                    shading.clone(),
                    TexrectBlendRegisters::default(),
                    &resident,
                    &declared,
                    texture,
                    None,
                )
            }
        }
        .unwrap();
        std::hint::black_box(completed.device_bytes().device_bytes().len());
    };
    for _ in 0..8 {
        run(RasterDifferentialLane::GenericTerminalOracle);
        run(RasterDifferentialLane::Specialized);
    }
    let mut generic = Vec::with_capacity(20);
    let mut specialized = Vec::with_capacity(20);
    for sample in 0..20 {
        let measure = |lane, samples: &mut Vec<u128>| {
            let start = std::time::Instant::now();
            for _ in 0..3 {
                run(lane);
            }
            samples.push(start.elapsed().as_nanos());
        };
        if sample & 1 == 0 {
            measure(RasterDifferentialLane::GenericTerminalOracle, &mut generic);
            measure(RasterDifferentialLane::Specialized, &mut specialized);
        } else {
            measure(RasterDifferentialLane::Specialized, &mut specialized);
            measure(RasterDifferentialLane::GenericTerminalOracle, &mut generic);
        }
    }
    generic.sort_unstable();
    specialized.sort_unstable();
    let generic_median = generic[generic.len() / 2] as f64 / 3.0;
    let specialized_median = specialized[specialized.len() / 2] as f64 / 3.0;
    println!(
        "[fog-noise-microbench] samples=20 calls_per_sample=3 generic_median_ns={generic_median:.0} specialized_median_ns={specialized_median:.0} speedup={:.3}x reduction={:.1}%",
        generic_median / specialized_median,
        100.0 * (generic_median - specialized_median) / generic_median,
    );
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn required_host_hot_compute_color_matches_ordered_cpu_bytes_ten_times() {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    fn block_on<F: Future>(future: F) -> F::Output {
        struct ThreadWake(std::thread::Thread);
        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = pin!(future);
        loop {
            match Future::poll(future.as_mut(), &mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    let width = 32u32;
    let height = 24u32;
    let triangle = bench_textured_triangle(20.0, 16);
    let key = key_at(width, height);
    let declared = declared_accesses(key, &triangle, None);
    let mut resident = Vec::with_capacity((width * height * 2) as usize);
    for pixel in 0..width * height {
        let rgba16 = (((pixel * 13) & 0x1f) << 11)
            | (((pixel * 7) & 0x1f) << 6)
            | (((pixel * 3) & 0x1f) << 1)
            | (pixel & 1);
        resident.extend_from_slice(&(rgba16 as u16).to_be_bytes());
    }
    let tmem = BenchTmem::new();
    let tile = bench_tile_binding();
    let other_mode = OtherMode::from_wire(0x0008_acef, 0x0050_41c8);
    let environment = Color4::from_wire(ENV_WIRE);
    let primitive = PrimColor::from_wire(PRIM_LOD_W0, PRIM_WIRE);
    let second_environment = Color4::from_wire(0x1020_3040);
    let second_primitive = PrimColor::from_wire(0, 0xc080_40a0);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let mut expected = resident.clone();
    for (draw_environment, draw_primitive) in [
        (environment, primitive),
        (second_environment, second_primitive),
    ] {
        let completed = execute_raw_triangle(
            &candidate,
            other_mode,
            &triangle,
            TexrectShading::new(
                CombineParams::from_wire(0xfc51_96a3, 0x112c_fe7f),
                draw_environment,
                draw_primitive,
            ),
            TexrectBlendRegisters::default(),
            &expected,
            &declared,
            Some(RawTriangleTexture {
                tile,
                tmem: &tmem,
                lut_mode: crate::TextureLutMode::Disabled,
            }),
            None,
        )
        .expect("CPU hot-state oracle must rasterize each ordered draw");
        expected = completed.device_bytes().device_bytes().to_vec();
    }

    let requested = block_on(
        crate::UninitializedTrianglePipeline::new(crate::HeadlessBackend::AnyNative).request(),
    )
    .unwrap();
    let mut renderer = match requested {
        crate::TrianglePipelineDeviceOutcome::Ready(renderer) => renderer,
        crate::TrianglePipelineDeviceOutcome::NoAdapter(no_adapter) => panic!(
            "required host GPU evidence unavailable: typed no-adapter for {:?}",
            no_adapter.requested()
        ),
    };
    let device_triangles = [
        crate::ComputeCoverageTriangle::from_raw(triangle).with_material(environment, primitive),
        crate::ComputeCoverageTriangle::from_raw(triangle)
            .with_material(second_environment, second_primitive),
    ];
    let tile_params = crate::TileBindingParams::bound(tile.descriptor(), tile.size())
        .with_lut_mode(crate::TextureLutMode::Disabled);
    let projection = tmem.projection();
    for run in 1..=10 {
        let actual = renderer
            .compute_triangle_hot_color(
                crate::TriangleTargetExtent { width, height },
                &resident,
                &device_triangles,
                &projection,
                tile_params,
            )
            .expect("hot compute color must complete");
        if actual != expected {
            let byte = actual
                .iter()
                .zip(&expected)
                .position(|(actual, expected)| actual != expected)
                .expect("unequal buffers have a mismatching byte");
            panic!(
                "hot compute color differential run {run}: first mismatch at byte {byte} \
                 (pixel {}): GPU={:#04x}, CPU={:#04x}",
                byte / 2,
                actual[byte],
                expected[byte]
            );
        }
    }

    assert_eq!(
        renderer.compute_hot_color_resource_generations(),
        1,
        "ten identical submissions must allocate one high-water resource generation"
    );

    let full_coverage_mode = OtherMode::from_wire(0x0008_ecef, 0x0050_4240);
    let full_coverage_completed = execute_raw_triangle(
        &candidate,
        full_coverage_mode,
        &triangle,
        TexrectShading::new(
            CombineParams::from_wire(0xfc30_9661, 0x552e_ff7f),
            environment,
            primitive,
        ),
        TexrectBlendRegisters::default(),
        &resident,
        &declared,
        Some(RawTriangleTexture {
            tile,
            tmem: &tmem,
            lut_mode: crate::TextureLutMode::Ia16,
        }),
        None,
    )
    .expect("CPU full-coverage program oracle must rasterize");
    let full_coverage_expected = full_coverage_completed
        .device_bytes()
        .device_bytes()
        .to_vec();
    // At (2, 1) the row latch clears both texture offsets. Texel (0, 0)
    // indexes IA16 palette entry 11 (195, 232). Combined RGB (158, 195, 79)
    // blended over RGB5 (26, 14, 6) with weight 115/255 packs to 0xbc8f.
    let offset = (width as usize + 2) * 2;
    assert_eq!(&full_coverage_expected[offset..offset + 2], &[0xbc, 0x8f]);
    let full_coverage_program = crate::targets::ComputeRasterProgramKey::try_admit_program(
        CombineParams::from_wire(0xfc30_9661, 0x552e_ff7f),
        full_coverage_mode,
        true,
    )
    .expect("full-coverage fixture program is exactly admitted")
    .shader_id();
    let full_coverage_triangle = [crate::ComputeCoverageTriangle::from_raw(triangle)
        .with_material(environment, primitive)
        .with_program(full_coverage_program)];
    let full_coverage_tile = crate::TileBindingParams::bound(tile.descriptor(), tile.size())
        .with_lut_mode(crate::TextureLutMode::Ia16);
    for run in 1..=10 {
        let actual = renderer
            .compute_triangle_hot_color(
                crate::TriangleTargetExtent { width, height },
                &resident,
                &full_coverage_triangle,
                &projection,
                full_coverage_tile,
            )
            .expect("full-coverage compute color must complete");
        if actual != full_coverage_expected {
            let byte = actual
                .iter()
                .zip(&full_coverage_expected)
                .position(|(actual, expected)| actual != expected)
                .expect("unequal buffers have a mismatching byte");
            panic!(
                "full-coverage compute differential run {run}: first mismatch at byte {byte} \
                 (pixel {}): GPU={:#04x}, CPU={:#04x}, GPU pixel={:02x?}, CPU pixel={:02x?}",
                byte / 2,
                actual[byte],
                full_coverage_expected[byte],
                &actual[byte / 2 * 2..byte / 2 * 2 + 2],
                &full_coverage_expected[byte / 2 * 2..byte / 2 * 2 + 2],
            );
        }
    }

    let fog_mode = OtherMode::from_wire(0x0018_ac8f, 0x0050_4240);
    let mut fog_expected = resident.clone();
    for (draw_environment, draw_primitive) in [
        (environment, primitive),
        (second_environment, second_primitive),
    ] {
        let fog_completed = execute_raw_triangle(
            &candidate,
            fog_mode,
            &triangle,
            TexrectShading::new(
                CombineParams::from_wire(0xfc15_96a3, 0xf0ff_fe38),
                draw_environment,
                draw_primitive,
            ),
            TexrectBlendRegisters::default(),
            &fog_expected,
            &declared,
            Some(RawTriangleTexture {
                tile,
                tmem: &tmem,
                lut_mode: crate::TextureLutMode::Disabled,
            }),
            None,
        )
        .expect("CPU fog program oracle must rasterize each ordered draw");
        fog_expected = fog_completed.device_bytes().device_bytes().to_vec();
    }
    let fog_triangles = [
        crate::ComputeCoverageTriangle::from_raw(triangle)
            .with_material(environment, primitive)
            .with_program(
                crate::targets::ComputeRasterProgramKey::try_admit_program(
                    CombineParams::from_wire(0xfc15_96a3, 0xf0ff_fe38),
                    fog_mode,
                    true,
                )
                .expect("fog fixture program is exactly admitted")
                .shader_id(),
            ),
        crate::ComputeCoverageTriangle::from_raw(triangle)
            .with_material(second_environment, second_primitive)
            .with_program(
                crate::targets::ComputeRasterProgramKey::try_admit_program(
                    CombineParams::from_wire(0xfc15_96a3, 0xf0ff_fe38),
                    fog_mode,
                    true,
                )
                .expect("fog fixture program is exactly admitted")
                .shader_id(),
            ),
    ];
    for run in 1..=10 {
        let actual = renderer
            .compute_triangle_hot_color(
                crate::TriangleTargetExtent { width, height },
                &resident,
                &fog_triangles,
                &projection,
                tile_params,
            )
            .expect("fog compute color must complete");
        if actual != fog_expected {
            let byte = actual
                .iter()
                .zip(&fog_expected)
                .position(|(actual, expected)| actual != expected)
                .expect("unequal buffers have a mismatching byte");
            panic!(
                "fog compute differential run {run}: first mismatch at byte {byte} \
                 (pixel {}): GPU={:#04x}, CPU={:#04x}, GPU pixel={:02x?}, CPU pixel={:02x?}",
                byte / 2,
                actual[byte],
                fog_expected[byte],
                &actual[byte / 2 * 2..byte / 2 * 2 + 2],
                &fog_expected[byte / 2 * 2..byte / 2 * 2 + 2],
            );
        }
    }

    // Both non-AA compute programs must leave the half-covered first
    // column untouched, even when every covered sample would write color.
    let partial = bench_textured_triangle_at(1.5, 20.5, 16, 0);
    let fog_program = crate::targets::ComputeRasterProgramKey::try_admit_program(
        CombineParams::from_wire(0xfc15_96a3, 0xf0ff_fe38),
        fog_mode,
        true,
    )
    .unwrap()
    .shader_id();
    for (program, binding) in [
        (full_coverage_program, full_coverage_tile),
        (fog_program, tile_params),
    ] {
        let draw = crate::ComputeCoverageTriangle::from_raw(partial)
            .with_material(environment, primitive)
            .with_program(program);
        let actual = renderer
            .compute_triangle_hot_color(
                crate::TriangleTargetExtent { width, height },
                &resident,
                &[draw],
                &projection,
                binding,
            )
            .unwrap();
        for y in 0..16 {
            let start = (y * width as usize + 1) * 2;
            assert_eq!(
                &actual[start..start + 2],
                &resident[start..start + 2],
                "program {program} row {y}"
            );
        }
        assert_ne!(actual, resident);
    }

    let coverage_fog_mode = OtherMode::from_wire(0x0018_ac8f, 0x0f0a_7008);
    let coverage_fog_environment = Color4::from_wire(u32::MAX);
    let coverage_fog_primitive = PrimColor::from_wire(0, 0x0000_00fe);
    let coverage_fog_tile = coverage_fog_tile_binding();
    let coverage_fog_completed = execute_raw_triangle(
        &candidate,
        coverage_fog_mode,
        &triangle,
        TexrectShading::new(
            CombineParams::from_wire(0xfc15_fea3, 0xf00f_f23f),
            coverage_fog_environment,
            coverage_fog_primitive,
        ),
        TexrectBlendRegisters::default(),
        &resident,
        &declared,
        Some(RawTriangleTexture {
            tile: coverage_fog_tile,
            tmem: &tmem,
            lut_mode: crate::TextureLutMode::Rgba16,
        }),
        None,
    )
    .expect("CPU coverage fog program oracle must rasterize");
    let coverage_fog_expected = coverage_fog_completed
        .device_bytes()
        .device_bytes()
        .to_vec();
    let coverage_fog_triangles = [crate::ComputeCoverageTriangle::from_raw(triangle)
        .with_material(coverage_fog_environment, coverage_fog_primitive)
        .with_program(3)];
    let coverage_fog_tile_params =
        crate::TileBindingParams::bound(coverage_fog_tile.descriptor(), coverage_fog_tile.size())
            .with_lut_mode(crate::TextureLutMode::Rgba16);
    for run in 1..=10 {
        let actual = renderer
            .compute_triangle_hot_color(
                crate::TriangleTargetExtent { width, height },
                &resident,
                &coverage_fog_triangles,
                &projection,
                coverage_fog_tile_params,
            )
            .expect("coverage fog compute color must complete");
        if actual != coverage_fog_expected {
            let byte = actual
                .iter()
                .zip(&coverage_fog_expected)
                .position(|(actual, expected)| actual != expected)
                .expect("unequal buffers have a mismatching byte");
            panic!(
                "coverage fog compute differential run {run}: first mismatch at byte {byte} \
                 (pixel {}): GPU={:#04x}, CPU={:#04x}, GPU pixel={:02x?}, CPU pixel={:02x?}",
                byte / 2,
                actual[byte],
                coverage_fog_expected[byte],
                &actual[byte / 2 * 2..byte / 2 * 2 + 2],
                &coverage_fog_expected[byte / 2 * 2..byte / 2 * 2 + 2],
            );
        }
    }

    let mut second_tmem = BenchTmem::new();
    for texel in second_tmem.bytes.chunks_exact_mut(2) {
        texel.copy_from_slice(&0xf801u16.to_be_bytes());
    }
    let second_projection = second_tmem.projection();
    let first_gpu = renderer
        .compute_triangle_hot_color(
            crate::TriangleTargetExtent { width, height },
            &resident,
            &device_triangles[..1],
            &projection,
            tile_params,
        )
        .expect("first single-state GPU draw must complete");
    let sequential_gpu = renderer
        .compute_triangle_hot_color(
            crate::TriangleTargetExtent { width, height },
            &first_gpu,
            &device_triangles[1..],
            &second_projection,
            tile_params,
        )
        .expect("second distinct single-state GPU draw must complete");
    assert_ne!(
        sequential_gpu, expected,
        "the distinct second TMEM fixture must observably change the result"
    );

    // Force a typed boundary between the two draws. The chain must preserve
    // painter's order and select each draw's distinct TMEM state without
    // uploading or reading back the intermediate target.
    let chained = [
        crate::targets::ComputeHotColorDispatch {
            triangles: &device_triangles[..1],
            tmem: &projection,
            tile: tile_params,
            first_row: 0,
            row_count: height,
            first_column: 2,
            column_count: 20,
        },
        crate::targets::ComputeHotColorDispatch {
            triangles: &device_triangles[1..],
            tmem: &second_projection,
            tile: tile_params,
            first_row: 0,
            row_count: height,
            first_column: 2,
            column_count: 20,
        },
    ];
    for run in 1..=10 {
        let actual = renderer
            .compute_triangle_hot_color_chain(
                crate::TriangleTargetExtent { width, height },
                &resident,
                &chained,
            )
            .expect("ordered compute-color chain must complete");
        if actual != sequential_gpu {
            let byte = actual
                .iter()
                .zip(&sequential_gpu)
                .position(|(actual, expected)| actual != expected)
                .expect("unequal buffers have a mismatching byte");
            panic!(
                "distinct-TMEM chain differential run {run}: first mismatch at byte {byte} \
                 (pixel {}): chain={:#04x}, sequential={:#04x}, matches_shared_state={}",
                byte / 2,
                actual[byte],
                sequential_gpu[byte],
                actual == expected,
            );
        }
    }

    // Exercise a missing tile binding on the shader, before any TMEM reads.
    let refusal_chain = [
        crate::targets::ComputeHotColorDispatch {
            triangles: &device_triangles[..1],
            tmem: &projection,
            tile: crate::TileBindingParams::unbound(),
            first_row: 0,
            row_count: height,
            first_column: 2,
            column_count: 20,
        },
        crate::targets::ComputeHotColorDispatch {
            triangles: &device_triangles[1..],
            tmem: &second_projection,
            tile: tile_params,
            first_row: 0,
            row_count: height,
            first_column: 2,
            column_count: 20,
        },
    ];
    for run in 1..=10 {
        let error = renderer
            .compute_triangle_hot_color_chain(
                crate::TriangleTargetExtent { width, height },
                &resident,
                &refusal_chain,
            )
            .expect_err("a later successful state must not hide the first TMEM refusal");
        match error {
            crate::TrianglePipelineError::ComputeColorBatchTmemStatus {
                batch,
                pixel,
                status,
            } => {
                assert_eq!(batch, 0, "refusal run {run} must name the first state");
                assert!(
                    pixel < (width * height) as usize,
                    "refusal run {run} must name a target pixel"
                );
                assert_eq!(
                    status, 1,
                    "refusal run {run} must retain the missing tile status"
                );
            }
            other => panic!("refusal run {run} returned the wrong error: {other}"),
        }
    }
    assert_eq!(
        renderer.compute_hot_color_resource_generations(),
        2,
        "ten identical two-dispatch chains must add exactly one high-water slot"
    );
}

#[test]
#[ignore = "timing microbenchmark; run with --ignored --nocapture"]
fn texture_plane_raster_microbench() {
    // A wide, tall box: long horizontal runs, many covered pixels.
    let width_px = 300.0_f64;
    let rows: i16 = 220;
    let target_w: u32 = 320;
    let target_h: u32 = 240;

    let triangle = bench_textured_triangle(width_px, rows);
    assert!(
        triangle.flags().textured() && triangle.flags().shaded(),
        "microbench triangle must be shaded+textured (0x0e)"
    );

    let key = key_at(target_w, target_h);
    let declared = declared_accesses(key, &triangle, None);
    let resident = vec![0u8; (target_w * target_h * 2) as usize];

    let tmem = BenchTmem::new();
    let tile = bench_tile_binding();
    // Perspective ON (G_TP_PERSP, other-mode high bit 19): matches WM2000's
    // hot path. The perspective divide is unchanged by this optimization; it
    // is the S/T/W plane VALUES that are now stepped.
    let point_mode = OtherMode::from_wire(1 << 19, 0);

    // Combiner reads TEXEL0 so the textured path is genuinely exercised.
    let (clow, chigh) = crate::wire_words::passthrough_combine(crate::wire_words::D_SLOT_TEXEL0);
    let shading = TexrectShading::new(
        CombineParams::from_wire(clow, chigh),
        Color4::from_wire(ENV_WIRE),
        PrimColor::from_wire(PRIM_LOD_W0, PRIM_WIRE),
    );

    // One call to measure the covered-pixel count and confirm it draws.
    let make_texture = || RawTriangleTexture {
        tile,
        tmem: &tmem,
        lut_mode: crate::TextureLutMode::Disabled,
    };
    let first = execute_raw_triangle(
        &{
            let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
            registry.begin_candidate(key).unwrap()
        },
        point_mode,
        &triangle,
        shading.clone(),
        TexrectBlendRegisters::default(),
        &resident,
        &declared,
        Some(make_texture()),
        None,
    )
    .expect("microbench triangle rasterizes");
    // Covered pixels = the number of pixels this triangle actually wrote.
    // Derive it from the write's rectangle intersected with coverage: the
    // simplest robust denominator is the count of pixels whose bytes changed
    // from the zero resident. Recompute deterministically from a run.
    let drawn = first.device_bytes().device_bytes().to_vec();
    let covered_pixels: u64 = (0..(target_w * target_h))
        .filter(|&p| {
            let o = (p * 2) as usize;
            drawn[o] != 0 || drawn[o + 1] != 0
        })
        .count() as u64;
    assert!(
        covered_pixels > 40_000,
        "microbench must cover a large, fixed pixel count, got {covered_pixels}"
    );

    // Warm up, then time point and the WM2000-dominant bilinear lane in the
    // same binary so compiler and host conditions are shared.
    let iters = 200u64;
    for (label, mode_high) in [("point", 1 << 19), ("bilinear", (1 << 19) | (2 << 12))] {
        let other_mode = OtherMode::from_wire(mode_high, 0);
        for _ in 0..20 {
            let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
            let candidate = registry.begin_candidate(key).unwrap();
            let _ = execute_raw_triangle(
                &candidate,
                other_mode,
                &triangle,
                shading.clone(),
                TexrectBlendRegisters::default(),
                &resident,
                &declared,
                Some(make_texture()),
                None,
            )
            .unwrap();
        }

        let start = std::time::Instant::now();
        for _ in 0..iters {
            let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
            let candidate = registry.begin_candidate(key).unwrap();
            let completed = execute_raw_triangle(
                &candidate,
                other_mode,
                &triangle,
                shading.clone(),
                TexrectBlendRegisters::default(),
                &resident,
                &declared,
                Some(make_texture()),
                None,
            )
            .unwrap();
            // Consume the result so the whole call cannot be optimized away.
            std::hint::black_box(completed.device_bytes().device_bytes().len());
        }
        let elapsed = start.elapsed();

        let total_pixels = covered_pixels * iters;
        let ns_per_pixel = elapsed.as_nanos() as f64 / total_pixels as f64;
        println!(
            "[raster-microbench] lane={label} covered_pixels={covered_pixels} iters={iters} \
             total_ns={} ns_per_covered_pixel={ns_per_pixel:.3}",
            elapsed.as_nanos()
        );
    }
}

#[test]
fn textured_triangle_selects_the_programmed_filter_lane_for_ten_runs() {
    // Non-perspective conversion divides the Q16.16 planes by 2^16, so an
    // origin of raw S10.5 value 16 places every first sample at exact `(0.5, 0.5)`
    // in its texture cell, exercising real-silicon `MID_TEXEL` 4-corner averaging
    // versus 3-point bilinear and point sampling.
    let triangle = bench_textured_triangle_with_origin(20.0, 16, 16);
    let key = key_at(32, 24);
    let declared = declared_accesses(key, &triangle, None);
    let resident = vec![0u8; (32 * 24 * 2) as usize];
    let tmem = BenchTmem::new();
    let tile = bench_tile_binding();
    let (clow, chigh) = crate::wire_words::passthrough_combine(crate::wire_words::D_SLOT_TEXEL0);
    let shading = TexrectShading::new(
        CombineParams::from_wire(clow, chigh),
        Color4::from_wire(ENV_WIRE),
        PrimColor::from_wire(PRIM_LOD_W0, PRIM_WIRE),
    );
    let run = |filter_bits: u32| {
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        execute_raw_triangle(
            &candidate,
            OtherMode::from_wire(filter_bits << 12, 0),
            &triangle,
            shading.clone(),
            TexrectBlendRegisters::default(),
            &resident,
            &declared,
            Some(RawTriangleTexture {
                tile,
                tmem: &tmem,
                lut_mode: crate::TextureLutMode::Disabled,
            }),
            None,
        )
        .unwrap()
        .device_bytes()
        .device_bytes()
        .to_vec()
    };

    let point = run(0);
    let bilinear = run(2);
    let average = run(3);
    assert_ne!(point, bilinear, "always-point sampling must be observable");
    assert_ne!(point, average, "average must not collapse to point");
    assert_ne!(
        bilinear, average,
        "three-nearest must not become box average"
    );
    for repetition in 1..=10 {
        assert_eq!(run(0), point, "point repetition {repetition}");
        assert_eq!(run(2), bilinear, "bilinear repetition {repetition}");
        assert_eq!(run(3), average, "average repetition {repetition}");
    }
}

/// `raster_triangle`'s per-pixel depth decision must be a no-op when depth is
/// DISABLED: a draw with no depth wiring (`depth == None`) and a draw carrying
/// a depth binding whose `Z_CMP` and `Z_UPD` are both clear must produce the
/// byte-identical framebuffer -- and the second must not touch the depth cells.
///
/// This guards the z-buffer feature's own invariant. When depth is disabled
/// the compare arm never runs (`passes_depth` falls to `_ => true`, no compare)
/// and the commit is gated off (no update), so a disabled depth binding reduces
/// to the same unconditional painter's-order write a non-z draw does. The test
/// rasterizes the microbench's shaded+textured (0x0e) triangle both ways and
/// asserts the colour bytes match and the seeded cells are untouched, so a
/// future edit to the depth path cannot silently change a non-z draw's output.
#[test]
fn depth_free_and_depth_present_paths_agree_on_a_depth_disabled_draw() {
    let width_px = 120.0_f64;
    let rows: i16 = 90;
    let target_w: u32 = 160;
    let target_h: u32 = 120;

    let triangle = bench_textured_triangle(width_px, rows);
    assert!(
        triangle.flags().textured() && triangle.flags().shaded(),
        "agreement triangle must be shaded+textured (0x0e)"
    );

    let key = key_at(target_w, target_h);
    let declared = declared_accesses(key, &triangle, None);
    // A recognizable non-zero sentinel rather than zeros: with a zero
    // resident, "the raster wrote black" and "the raster wrote nothing" are
    // indistinguishable, and the agreement assertion below would be
    // satisfied by a draw that produced no pixel at all (follow-up 5.1b).
    let resident = vec![0x5Au8; (target_w * target_h * 2) as usize];

    let tmem = BenchTmem::new();
    let tile = bench_tile_binding();
    // Perspective ON, RGB dither disabled so the hand-decoded RGBA16 texel
    // round-trips without 4x4 MagicSquare perturbation.
    let other_mode = OtherMode::from_wire((1 << 19) | (3 << 6), 0);

    let (clow, chigh) = crate::wire_words::passthrough_combine(crate::wire_words::D_SLOT_TEXEL0);
    let shading = TexrectShading::new(
        CombineParams::from_wire(clow, chigh),
        Color4::from_wire(ENV_WIRE),
        PrimColor::from_wire(PRIM_LOD_W0, PRIM_WIRE),
    );

    let make_texture = || RawTriangleTexture {
        tile,
        tmem: &tmem,
        lut_mode: crate::TextureLutMode::Disabled,
    };

    // Depth-FREE path: `depth == None`.
    let free = {
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        execute_raw_triangle(
            &candidate,
            other_mode,
            &triangle,
            shading.clone(),
            TexrectBlendRegisters::default(),
            &resident,
            &declared,
            Some(make_texture()),
            None,
        )
        .expect("depth-free draw rasterizes")
        .device_bytes()
        .device_bytes()
        .to_vec()
    };

    // Depth-PRESENT path: a `Some(depth)` with compare AND update both off.
    // The cells are seeded non-zero to prove the disabled path does not read
    // them; `ReadOnly` rules out a write.
    let cells = vec![DepthCell::image(0x1234, 0x5); key.extent().pixels() as usize];
    let present = {
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        execute_raw_triangle(
            &candidate,
            other_mode,
            &triangle,
            shading.clone(),
            TexrectBlendRegisters::default(),
            &resident,
            &declared,
            Some(make_texture()),
            Some(RawTriangleDepth {
                cells: DepthCells::ReadOnly(&cells),
                compare: false,
                mode: crate::state::DepthMode::Opaque,
                source_is_primitive: true,
                prim_depth: Some(crate::state::PrimDepth::from_wire(0x0001_0000)),
            }),
        )
        .expect("depth-present (disabled) draw rasterizes")
        .device_bytes()
        .device_bytes()
        .to_vec()
    };

    assert_eq!(
        free, present,
        "depth-free and depth-present (Z_CMP=Z_UPD=0) paths must produce \
         byte-identical framebuffers for a depth-disabled draw"
    );

    // ------------------------------------------------------------------
    // Independent oracle (follow-up 5.1b).
    //
    // Both assertions above are lane-vs-lane on the colour buffer: both
    // arms run `execute_raw_triangle`, so a colour-path drift is common to
    // both and cancels, and (before the sentinel resident above) a draw
    // that wrote nothing satisfied both. What follows is derived from the
    // triangle's own wire words and one hand-decoded TMEM texel, with no
    // second run of the raster.
    //
    // Coverage geometry. `bench_textured_triangle(120.0, 90)` builds
    // `Tri::flat().left_major().edges(2.0, 2.0 + 120.0).rows(0..90)`, an
    // axis-aligned box: columns 2..122 on rows 0..90, inside the 160x120
    // target. Every pixel in that rectangle is written; every pixel outside
    // it keeps the 0x5A sentinel.
    //
    // Top-left texel. The S/T planes start at 0 with W = 1 << 20, so pixel
    // (2, 0) samples texel (0, 0). `bench_tile_binding` is RGBA/16-bit with
    // `tmem_word_address = 0`, so that texel is TMEM bytes 0 and 1, which
    // `BenchTmem::new` fills with `i * 37 + 11`:
    //   byte 0 = 11 = 0x0B, byte 1 = 48 = 0x30  ->  texel word 0x0B30
    // RGBA5551 unpack of 0x0B30:
    //   R5 = (0x0B30 >> 11) & 0x1F =  1
    //   G5 = (0x0B30 >>  6) & 0x1F = 12
    //   B5 = (0x0B30 >>  1) & 0x1F = 24
    // expanded by `(v << 3) | (v >> 2)`: R = 8, G = 99, B = 198.
    // The latched program is `passthrough_combine(D_SLOT_TEXEL0)`, i.e.
    // `(A - B) * C + D` with D = Texel0 and A = B = C = Zero, so the
    // combined colour is that texel unchanged. Repacking to RGBA16 truncates
    // each channel by `>> 3`, recovering R5 = 1, G5 = 12, B5 = 24:
    //   (1 << 11) | (12 << 6) | (24 << 1) = 0x0B30
    // and bit 0 is the stored coverage bit, set for this full fragment
    // (`AA_EN`/`IM_RD` clear in other-mode low 0, `CVG_DST_CLAMP` with image
    // read disabled stores the pixel coverage 8, whose `stored()` is 7 and
    // whose bit 2 is 1). Expected word: 0x0B31.
    const TOP_LEFT_EXPECTED: [u8; 2] = [0x0B, 0x31];
    let at = |x: usize, y: usize| {
        let offset = (y * target_w as usize + x) * 2;
        [free[offset], free[offset + 1]]
    };
    assert_eq!(
        at(2, 0),
        TOP_LEFT_EXPECTED,
        "the triangle's top-left covered pixel must hold the hand-decoded texel"
    );
    // The left edge pixel one column outside the triangle, and the row one
    // past its last, must be untouched.
    assert_eq!(at(1, 0), [0x5A, 0x5A], "column 1 is outside the triangle");
    assert_eq!(
        at(122, 0),
        [0x5A, 0x5A],
        "column 122 is outside the triangle"
    );
    assert_eq!(at(2, 90), [0x5A, 0x5A], "row 90 is past the triangle");

    // Non-vacuity: exactly the 120x90 covered rectangle changed, so the
    // agreement assertion above cannot be satisfied by "nothing drawn".
    assert_ne!(free, resident, "the agreement draw must write colour");
    let changed_pixels = (0..target_h as usize)
        .flat_map(|y| (0..target_w as usize).map(move |x| (x, y)))
        .filter(|&(x, y)| at(x, y) != [0x5A, 0x5A])
        .count();
    assert_eq!(
        changed_pixels,
        120 * 90,
        "the covered rectangle is columns 2..122 on rows 0..90"
    );
}

#[test]
fn hw3b_r2_specialized_wrap_clear_on_coverage_commits_depth_on_non_wrap() {
    let key = key_at(8, 4);
    let registry = ColorTargetRegistry::try_new(layout(), 4).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();

    // Exact EnvTexelLerpSourceOverRgba16 with WrapClearOnCoverage + Z_CMP | Z_UPD:
    // OneCycle, G_CD_DISABLE (3<<6), G_AD_NOISE (2<<4);
    // low: Z_SOURCE_SEL (1<<2) | AA_EN (1<<3) | Z_CMP (1<<4) | Z_UPD (1<<5) | IM_RD (1<<6) |
    //      CLR_ON_CVG (1<<7) | CVG_DST_WRAP (1<<8) | FORCE_BL (1<<14) | M=FB (1<<22).
    let mode = OtherMode::from_wire(
        (3 << 6) | (2 << 4),
        (1 << 2)
            | (1 << 3)
            | (1 << 4)
            | (1 << 5)
            | (1 << 6)
            | (1 << 7)
            | (1 << 8)
            | (1 << 14)
            | (1 << 22),
    );
    let combine = CombineParams::from_wire(
        (5 << 20) | (3 << 15) | (1 << 12) | (3 << 9) | (5 << 5) | 3,
        (1 << 28)
            | (1 << 24)
            | (1 << 21)
            | (3 << 18)
            | (1 << 15)
            | (7 << 12)
            | (7 << 9)
            | (1 << 6)
            | (7 << 3)
            | 7,
    );
    let shading = TexrectShading::new(
        combine,
        Color4::from_wire(0xf800_00ff),
        PrimColor::from_wire(0, 0x8080_80ff),
    );
    let blend_state = TexrectBlendRegisters::default().mode_state(mode);
    // Confirm this genuinely hits the specialized EnvTexelLerpSourceOverRgba16 (WrapClearOnCoverage) path!
    let specialized = EnvTexelLerpSourceOverRgba16Program::try_admit(
        ColorTargetFormat::Rgba16,
        shading.clone(),
        blend_state,
        TexrectCombinerEvaluation::OneCycle,
        true,
    )
    .expect("must admit EnvTexelLerpSourceOverRgba16");
    assert_eq!(specialized.coverage, SourceOverRgba16Coverage::WrapClearOnCoverage);

    // Textured triangle with half-pixel left edge at x = 1.5 -> column 1 has prim_cov = 4!
    // Combined with seeded memory_coverage = 3, 4 + 3 = 7 <= 8 (non-wrapping CLR_ON_CVG!).
    let raw_words: [u32; 24] = [
        (0x0au32 << 24) | (1 << 23) | (2 * 4),
        0,
        (6u32 << 16),
        0,
        (1u32 << 16) | 0x8000,
        0,
        (6u32 << 16),
        0,
        0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let raw_bytes: Vec<u8> = raw_words.iter().flat_map(|w| w.to_be_bytes()).collect();
    let raw_tri = RawTriangle::decode(0x0a, &raw_bytes).unwrap();
    let tmem = crate::PhysicalTmemState::try_new().unwrap();
    let tile = TexrectTileBinding::try_from_neutral(
        fn64_render::NeutralTileDescriptor {
            format: fn64_render::NeutralImageFormat::Rgba,
            size: fn64_render::NeutralPixelSize::Bits16,
            line_words: 1,
            tmem_word_address: 0,
            palette: 0,
            s_mode: fn64_render::NeutralTileAddressMode { mirror: false, clamp: true },
            mask_s: 0,
            shift_s: 0,
            t_mode: fn64_render::NeutralTileAddressMode { mirror: false, clamp: true },
            mask_t: 0,
            shift_t: 0,
        },
        fn64_render::NeutralTileSize { low_s: 0, low_t: 0, high_s: 4, high_t: 4 },
    )
    .unwrap();

    // Seed background color to pure green (0x07c0, bit0=0 matching mem_cov=3) and far Z=0x3ffff.
    let mut resident = vec![0u8; 8 * 4 * 2];
    for px in resident.chunks_exact_mut(2) {
        px.copy_from_slice(&0x07c0u16.to_be_bytes());
    }
    let mut coverage = ColorCoverageState::unknown(key.extent());
    for pixel in 0..(8 * 4) {
        coverage.set_exact(pixel, crate::Coverage::new(3));
    }
    let mut depth_cells = vec![DepthCell::drawn(0x3ffff, 0); 8 * 4];
    let declared = declared_accesses(key, &raw_tri, None);

    let completed = execute_raw_triangle_with_coverage(
        &candidate,
        mode,
        &raw_tri,
        shading,
        TexrectBlendRegisters::default(),
        &resident,
        &declared,
        Some(RawTriangleTexture {
            tile,
            tmem: &tmem,
            lut_mode: crate::TextureLutMode::Disabled,
        }),
        Some(RawTriangleDepth {
            cells: DepthCells::ReadWrite(&mut depth_cells),
            compare: true,
            mode: crate::state::DepthMode::Opaque,
            source_is_primitive: true,
            prim_depth: Some(crate::state::PrimDepth::from_wire(0x1000_0000)),
        }),
        coverage,
    )
    .expect("specialized WrapClearOnCoverage triangle must execute");

    let out_bytes = completed.device_bytes().device_bytes();
    // Column 1 row 0 had prim_cov=4 + mem_cov=3 = 7 (non-wrapping CLR_ON_CVG):
    // 1. Color stays green (RGB5 0, 31, 0), coverage bit updates to 1 (stored=6 -> bit2=1 -> 0x07c1).
    assert_eq!(u16::from_be_bytes([out_bytes[2], out_bytes[3]]), 0x07c1);
    // 2. Depth MUST be committed to 0x1000 << 3 = 0x8000 (not left at 0x3ffff!).
    assert_eq!(
        depth_cells[1].z, 0x8000,
        "non-wrapping WrapClearOnCoverage must still commit depth (matching GenericTerminal)"
    );
}
