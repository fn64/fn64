use std::collections::BTreeMap;

use fn64_render::{NeutralImageFormat, NeutralPixelSize, NeutralTileAddressMode};
use fn64_render_ir::PhysicalMemoryLayout;

use super::*;
use crate::targets::{ColorTargetExtent, ColorTargetRegistry, CompletedColorTargetWrite, Rgba8};

const TARGET_WIDTH: u32 = 16;
const TARGET_HEIGHT: u32 = 16;
const FIXTURE_START: u32 = 0x400;
/// The RGBA16 halfword every fixture texel decodes to: red, opaque.
/// Distinct from the target's initialized blue so a written pixel is
/// unambiguous.
const TEXEL: u16 = 0xF801;
/// The colour the target is initialized to before the texrect runs.
/// Any pixel still holding this afterwards was NOT written.
const BACKGROUND: Rgba8 = Rgba8::new(0, 0, 255, 255);

fn layout() -> PhysicalMemoryLayout {
    PhysicalMemoryLayout::try_new(8 * 1024 * 1024).unwrap()
}

fn key() -> ColorTargetKey {
    ColorTargetKey::try_new(
        layout().address(FIXTURE_START).unwrap(),
        ColorTargetExtent::try_new(TARGET_WIDTH, TARGET_HEIGHT).unwrap(),
        ColorTargetFormat::Rgba16,
    )
    .unwrap()
}

/// A TMEM source holding one 16x16 RGBA16 tile of the single colour
/// [`TEXEL`], so every sampled texel is the same and a written pixel is
/// identified by its colour alone rather than by which texel it read.
struct FlatTmem {
    bytes: BTreeMap<u16, u8>,
}

impl FlatTmem {
    fn new() -> Self {
        let mut bytes = BTreeMap::new();
        // 16 rows of 16 RGBA16 texels: 32 bytes per row, 512 total.
        for address in 0..512u16 {
            bytes.insert(
                address,
                if address % 2 == 0 {
                    (TEXEL >> 8) as u8
                } else {
                    (TEXEL & 0xff) as u8
                },
            );
        }
        Self { bytes }
    }
}

impl crate::TmemByteSource for FlatTmem {
    fn snapshot(&self) -> crate::TmemSnapshotIdentity {
        crate::TmemByteSource::snapshot(&crate::PhysicalTmemState::try_new().unwrap())
    }

    fn valid_byte(&self, address: u16) -> Option<u8> {
        self.bytes.get(&address).copied()
    }
}

fn tile() -> TexrectTileBinding {
    TexrectTileBinding::try_from_neutral(
        fn64_render::NeutralTileDescriptor {
            format: NeutralImageFormat::Rgba,
            size: NeutralPixelSize::Bits16,
            // 16 texels * 2 bytes = 32 bytes = 4 TMEM words per row.
            line_words: 4,
            tmem_word_address: 0,
            palette: 0,
            s_mode: NeutralTileAddressMode::default(),
            mask_s: 0,
            shift_s: 0,
            t_mode: NeutralTileAddressMode::default(),
            mask_t: 0,
            shift_t: 0,
        },
        fn64_render::NeutralTileSize {
            low_s: 0,
            low_t: 0,
            // 10.2 fixed point: 15 pixels = 60 quarter-pixels.
            high_s: 60,
            high_t: 60,
        },
    )
    .unwrap()
}

/// Copy cycle: the sampled texel is blitted with no combiner and no
/// blender consulted, which is what the RDP does in that mode. Chosen
/// so this fixture needs no `SetCombine`, keeping the case about the
/// clip rather than about combiner setup.
fn copy_cycle_other_mode() -> OtherMode {
    // `cycle_type` is wire bits 20:21 of the high word; `2` is Copy
    // (`state.rs`'s `cycle_type()` decode).
    OtherMode::from_wire(2 << 20, 0)
}

/// Runs one texrect over a target pre-filled with [`BACKGROUND`], and
/// returns the resulting pixels plus the rectangle the write claimed.
fn run(
    draw: TexrectDraw,
    scissor: RdpScissorRect,
) -> Result<crate::targets::PrimitiveClip<(Vec<Rgba8>, TargetRectangle)>, TexrectExecutionError> {
    run_with_input_ownership(draw, scissor, false)
}

fn run_with_input_ownership(
    draw: TexrectDraw,
    scissor: RdpScissorRect,
    owned: bool,
) -> Result<crate::targets::PrimitiveClip<(Vec<Rgba8>, TargetRectangle)>, TexrectExecutionError> {
    run_with_tile(draw, scissor, owned, &FlatTmem::new())
}

fn run_with_tile(
    draw: TexrectDraw,
    scissor: RdpScissorRect,
    owned: bool,
    tmem: &FlatTmem,
) -> Result<crate::targets::PrimitiveClip<(Vec<Rgba8>, TargetRectangle)>, TexrectExecutionError> {
    let key = key();
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let full = TargetRectangle::try_new(0, 0, TARGET_WIDTH, TARGET_HEIGHT).unwrap();
    let plan = candidate.plan_rows(full).unwrap();
    let background = vec![BACKGROUND; key.extent().pixels() as usize];
    let device = crate::targets::pack_device_pixels(&candidate, &background).unwrap();
    let resident_bytes = device.device_bytes().to_vec();
    let _ = candidate
        .admit_completed_initialization(CompletedColorTargetWrite {
            key,
            generation: plan.generation,
            range: key.range(),
            rectangle: plan.rectangle,
            device_bytes: device,
            coverage: crate::targets::ColorCoverageState::unknown(key.extent()),
        })
        .unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let input = if owned {
        Cow::Owned(resident_bytes)
    } else {
        Cow::Borrowed(resident_bytes.as_slice())
    };
    let crate::targets::PrimitiveClip::Visible(completed) = execute_texture_rectangle(
        &candidate,
        copy_cycle_other_mode(),
        draw,
        tile(),
        tmem,
        TextureLutMode::Disabled,
        TexrectShading::new(
            CombineParams::from_wire(0, 0),
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0),
        ),
        TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0)),
        scissor,
        input,
        None,
    )? else {
        return Ok(crate::targets::PrimitiveClip::Empty);
    };
    let rectangle = completed.rectangle;
    let pixels = crate::targets::unpack_device_pixels(
        ColorTargetFormat::Rgba16,
        completed.device_bytes.device_bytes(),
    )
    .expect("the write's own bytes unpack");
    Ok(crate::targets::PrimitiveClip::Visible((
        pixels.into_vec(),
        rectangle,
    )))
}

#[test]
fn negative_origin_copy_matches_reference_after_field_scissor() {
    use fn64_render_reference::{gbi, raster::Framebuffer};
    use fn64_runtime::{RdramAddr, RdramViewMut};

    // Decode a regular copy rectangle to obtain a reference TMEM snapshot.
    // Screen coordinates are unsigned on the wire, so apply the signed
    // viewport at the raster boundary in both backends.
    let mut rdram = vec![0; 4096];
    let mut tmem = FlatTmem::new();
    let mut view = RdramViewMut::from_storage(&mut rdram);
    for y in 0..16u16 {
        for x in 0..16u16 {
            let texel = (x << 11) | (y << 6) | 1;
            let index = y * 32 + x * 2;
            view.write_u16(RdramAddr::from_offset(0x400 + u32::from(index)), texel);
            let address = index ^ ((y & 1) << 2);
            let [hi, lo] = texel.to_be_bytes();
            tmem.bytes.insert(address, hi);
            tmem.bytes.insert(address + 1, lo);
        }
    }
    let words: [u32; 16] = [
        0xef20_00f0,
        0, // Copy
        0xfd10_000f,
        0x400, // RGBA16, width 16
        0xf510_0800,
        0, // four words per row
        0xf400_0000,
        0x0003_c03c, // LoadTile
        0xf200_0000,
        0x0003_c03c, // SetTileSize
        0xe401_c014,
        0,
        0,
        0x1000_0400, // through (7,5), one texel per pixel
        0xdf00_0000,
        0, // end the decoder stream
    ];
    for (i, word) in words.into_iter().enumerate() {
        view.write_u32(RdramAddr::from_offset(0x100 + 4 * i as u32), word);
    }
    let mut rect = gbi::decode_raw_rdp_ops(&rdram, 0x100)
        .unwrap()
        .into_iter()
        .find_map(|op| {
            if let gbi::RenderOp::TextureRectangle(rect) = op {
                Some(rect)
            } else {
                None
            }
        })
        .unwrap();
    rect.ulx = -3.0;
    rect.uly = -2.0;
    rect.scissor = Some(gbi::ScissorRect {
        ulx: 1.0,
        uly: 0.0,
        lrx: 8.0,
        lry: 6.0,
        field: true,
        keep_odd: true,
    });
    for flip in [false, true] {
        rect.flip = flip;
        let mut reference = Framebuffer::new(16, 16);
        for color in reference.pixels.chunks_exact_mut(4) {
            color.copy_from_slice(&[0, 0, 255, 255]);
        }
        reference.draw_copy_texture_rectangle(&rect);
        let draw = TexrectDraw::try_from_planned_wire(
            RectViewportPixels {
                left: -3,
                top: -2,
                right: 8,
                bottom: 6,
            },
            0,
            0,
            4096,
            1024,
            true,
            flip,
            0,
            0,
        )
        .unwrap();
        let scissor = RdpScissorRect::from_wire_quarter_pixels(3, 4, 0, 32, 24);
        let (actual, claimed) = run_with_tile(draw, scissor, true, &tmem)
            .unwrap()
            .expect_visible("odd rows 1, 3 and 5 survive");
        assert_eq!(claimed, TargetRectangle::try_new(1, 1, 7, 5).unwrap());
        assert_ne!(pixel(&actual, 1, 1), BACKGROUND);
        for (i, (p, expected)) in actual
            .iter()
            .zip(reference.pixels.chunks_exact(4))
            .enumerate()
        {
            assert_eq!(
                [p.red, p.green, p.blue, p.alpha],
                expected,
                "flip={flip} pixel={i}"
            );
        }
    }
}

fn full_rect_draw() -> TexrectDraw {
    TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels {
            left: 0,
            top: 0,
            right: TARGET_WIDTH as i32,
            bottom: TARGET_HEIGHT as i32,
        },
        [0.0, 0.0],
        // 16 pixels across a 16-pixel rect: one S10.5 raw unit per
        // pixel, well inside the tile's 0..60 quarter-pixel bounds.
        [16.0 / 32.0, 16.0 / 32.0],
    )
    .unwrap()
}

fn pixel(pixels: &[Rgba8], x: u32, y: u32) -> Rgba8 {
    pixels[(y * TARGET_WIDTH + x) as usize]
}

#[test]
fn intensity_copy_refuses_visible_draws_only() {
    let target =
        ColorTargetKey::try_new(key().address(), key().extent(), ColorTargetFormat::Index8)
            .unwrap();
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(target).unwrap();
    let draw = |scissor| {
        execute_texture_rectangle(
            &candidate,
            copy_cycle_other_mode(),
            full_rect_draw(),
            tile(),
            &FlatTmem::new(),
            TextureLutMode::Disabled,
            TexrectShading::new(
                CombineParams::from_wire(0, 0),
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0),
            ),
            TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0)),
            scissor,
            Cow::Owned(vec![0; target.range().len() as usize]),
            None,
        )
    };
    assert!(matches!(
        draw(RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 16, 16)),
        Ok(crate::targets::PrimitiveClip::Visible(_))
    ));
    assert!(matches!(
        draw(RdpScissorRect::from_wire_quarter_pixels(0, 80, 80, 96, 96)),
        Ok(crate::targets::PrimitiveClip::Empty)
    ));
}

#[test]
fn owned_and_borrowed_resident_inputs_produce_identical_texrect_bytes() {
    let scissor = RdpScissorRect::from_wire_quarter_pixels(0, 16, 16, 48, 48);
    let borrowed = run_with_input_ownership(full_rect_draw(), scissor, false).unwrap();
    let owned = run_with_input_ownership(full_rect_draw(), scissor, true).unwrap();
    assert_eq!(owned, borrowed);
}

/// **The executor writes only the scissored span.**
///
/// A full-target rectangle under a scissor covering pixels 4..12 on
/// both axes leaves everything outside that box untouched. Derived by
/// hand from the wire layout: `ulx = uly = 16` quarter-pixels is pixel
/// 4, `lrx = lry = 48` quarter-pixels is pixel 12 exclusive. Public
/// libultra's `gDPSetScissor` encodes all four coordinates multiplied by
/// four into twelve-bit fields
/// (`ultra64/gbi.h:4794-4804`).
///
/// The scissor is strictly inside the 16x16 target on all four edges,
/// so a clip that consulted the target extent instead would write the
/// whole surface and fail every corner assertion below.
#[test]
fn the_executor_writes_only_the_scissored_span() {
    let scissor = RdpScissorRect::from_wire_quarter_pixels(0, 16, 16, 48, 48);
    let (pixels, _) = run(full_rect_draw(), scissor)
        .expect("a clipped rectangle draws")
        .expect_visible("clipped rect must be visible");
    // Inside the scissor: written.
    for (x, y) in [(4, 4), (11, 11), (8, 8), (4, 11), (11, 4)] {
        assert_ne!(
            pixel(&pixels, x, y),
            BACKGROUND,
            "({x}, {y}) is inside the scissor and must be written"
        );
    }
    // Outside it on each of the four sides, and at a corner: untouched.
    for (x, y) in [(3, 8), (12, 8), (8, 3), (8, 12), (0, 0), (15, 15)] {
        assert_eq!(
            pixel(&pixels, x, y),
            BACKGROUND,
            "({x}, {y}) is outside the scissor and must be untouched"
        );
    }
}

/// **The claimed rectangle is the clipped one, not the command's.**
///
/// `admit_completed_initialization` reads this rectangle as proof of
/// which pixels a write established. Claiming the unclipped rect would
/// assert proof over the pixels the scissor kept the executor away
/// from -- pixels that still hold whatever was there before.
#[test]
fn the_claimed_rectangle_is_the_clipped_rectangle() {
    let scissor = RdpScissorRect::from_wire_quarter_pixels(0, 16, 16, 48, 48);
    let (_, rectangle) = run(full_rect_draw(), scissor)
        .expect("a clipped rectangle draws")
        .expect_visible("clipped rect must be visible");
    assert_eq!(rectangle.x(), 4);
    assert_eq!(rectangle.y(), 4);
    assert_eq!(rectangle.width(), 8);
    assert_eq!(rectangle.height(), 8);
    // The command's own rectangle was the full 16x16 surface.
    assert_ne!(rectangle.width(), TARGET_WIDTH);
}

/// **A rectangle overhanging the target is DRAWN, not refused.**
///
/// This is the case the old `TexrectExecutionError::OutsideTarget`
/// refusal rejected outright, on the reasoning that "a clamped
/// rectangle would write pixels the RDP never covers." Pinned RT64
/// intersects the scissor and draw rectangles and keeps a non-empty
/// intersection instead of rejecting it
/// (`rt64/src/hle/rt64_rdp.cpp:1214-1223`),
/// and fn64's own reference renderer does the
/// same at `fn64-render-reference/src/raster/draw.rs:197-203`.
///
/// FAILS BEFORE this change with `OutsideTarget`; passes after, with
/// the surviving half of the rectangle drawn.
#[test]
fn a_rectangle_overhanging_the_target_is_drawn_rather_than_refused() {
    // Starts at pixel 8 and runs to 24 -- eight pixels past the
    // 16-pixel target on each axis.
    let draw = TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels {
            left: 8,
            top: 8,
            right: 24,
            bottom: 24,
        },
        [0.0, 0.0],
        [16.0 / 32.0, 16.0 / 32.0],
    )
    .unwrap();
    // Wide open: 16 pixels = 64 quarter-pixels, so the scissor bounds
    // nothing and the TARGET extent is what clips. That makes this case
    // about the overhang specifically.
    let scissor = RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 64, 64);
    let (pixels, rectangle) = run(draw, scissor)
        .expect("an overhanging rectangle draws")
        .expect_visible("surviving quarter must be visible");
    assert_eq!((rectangle.x(), rectangle.y()), (8, 8));
    assert_eq!((rectangle.width(), rectangle.height()), (8, 8));
    assert_ne!(pixel(&pixels, 8, 8), BACKGROUND, "the surviving quarter");
    assert_ne!(pixel(&pixels, 15, 15), BACKGROUND, "up to the last pixel");
    assert_eq!(pixel(&pixels, 7, 7), BACKGROUND, "outside the rectangle");
}

#[test]
fn a_fully_scissored_rectangle_clips_empty_through_the_executor() {
    let draw = TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels {
            left: 8,
            top: 8,
            right: 16,
            bottom: 16,
        },
        [0.0, 0.0],
        [8.0 / 32.0, 8.0 / 32.0],
    )
    .unwrap();
    let scissor = RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 8, 8);
    assert_eq!(
        run(draw, scissor).expect("scissored-away texrect is a valid 0-pixel draw"),
        crate::targets::PrimitiveClip::Empty
    );
}

/// A large texrect (`64x32 = 2,048` pixels, 32 rows) takes the parallel
/// `BandPool` path inside `execute_texture_rectangle_owned` and must match
/// single-row inline execution byte-for-byte on both device bytes and coverage.
#[test]
fn parallel_band_pool_texrect_matches_inline_byte_for_byte() {
    struct GradientTmem(crate::TmemSnapshotIdentity);
    impl crate::TmemByteSource for GradientTmem {
        fn snapshot(&self) -> crate::TmemSnapshotIdentity {
            self.0
        }
        fn valid_byte(&self, address: u16) -> Option<u8> {
            Some(((address as u32 * 37 + 13) & 0xff) as u8)
        }
    }

    const W: u32 = 64;
    const H: u32 = 32;
    let key = ColorTargetKey::try_new(
        layout().address(0x0010_0000).unwrap(),
        ColorTargetExtent::try_new(W, H).unwrap(),
        ColorTargetFormat::Rgba16,
    )
    .unwrap();
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let full = TargetRectangle::try_new(0, 0, W, H).unwrap();
    let plan = candidate.plan_rows(full).unwrap();
    let background = vec![BACKGROUND; key.extent().pixels() as usize];
    let device = crate::targets::pack_device_pixels(&candidate, &background).unwrap();
    let resident_bytes = device.device_bytes().to_vec();
    let _ = candidate
        .admit_completed_initialization(CompletedColorTargetWrite {
            key,
            generation: plan.generation,
            range: key.range(),
            rectangle: plan.rectangle,
            device_bytes: device,
            coverage: crate::targets::ColorCoverageState::unknown(key.extent()),
        })
        .unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    use crate::TmemByteSource as _;
    let tmem = GradientTmem(crate::PhysicalTmemState::try_new().unwrap().snapshot());
    let draw = TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels {
            left: 0,
            top: 0,
            right: W as i32,
            bottom: H as i32,
        },
        [0.0, 0.0],
        [1.0, 1.0],
    )
    .unwrap();
    let scissor = RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, (W * 4) as u16, (H * 4) as u16);
    let shading = TexrectShading::new(
        CombineParams::from_wire(0, 0),
        Color4::from_wire(0),
        PrimColor::from_wire(0, 0),
    );
    let blend = TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0));

    // Full 64x32 draw crosses the parallel BandPool threshold (2048 >= 1536 px, 32 >= 8 rows).
    let crate::targets::PrimitiveClip::Visible(parallel) = execute_texture_rectangle(
        &candidate,
        copy_cycle_other_mode(),
        draw,
        tile(),
        &tmem,
        TextureLutMode::Disabled,
        shading,
        blend,
        scissor,
        Cow::Owned(resident_bytes.clone()),
        None,
    )
    .expect("parallel texrect execution succeeds") else {
        panic!("full-target texrect must be visible");
    };

    // Row-by-row scissored oracle: each 1-row draw stays strictly inline (1 row < 8).
    let mut inline_bytes = resident_bytes;
    for y in 0..H {
        let row_scissor = RdpScissorRect::from_wire_quarter_pixels(
            0,
            0,
            (y * 4) as u16,
            (W * 4) as u16,
            ((y + 1) * 4) as u16,
        );
        let crate::targets::PrimitiveClip::Visible(row_done) = execute_texture_rectangle(
            &candidate,
            copy_cycle_other_mode(),
            draw,
            tile(),
            &tmem,
            TextureLutMode::Disabled,
            shading,
            blend,
            row_scissor,
            Cow::Owned(inline_bytes),
            None,
        )
        .expect("inline 1-row texrect execution succeeds") else {
            panic!("row {y} must be visible");
        };
        let row_start = (y * W) as usize;
        for x in 0..W as usize {
            assert_eq!(
                parallel.coverage.exact(row_start + x),
                row_done.coverage.exact(row_start + x),
                "parallel BandPool texrect coverage must match inline oracle at ({x}, {y})"
            );
        }
        inline_bytes = row_done.device_bytes.into_device_bytes().to_vec();
    }

    assert_eq!(
        parallel.device_bytes.device_bytes(),
        inline_bytes.as_slice(),
        "parallel BandPool texrect bytes must match inline row-by-row oracle byte-for-byte"
    );
}

/// A two-cycle texrect with `IM_RD` clear that reads memory only in cycle 1
/// stores the value
/// `fn64-render-reference` stores in
/// `two_cycle_memory_read_only_in_cycle_1_blends_like_one_cycle`: the
/// identity cycle 0 leaves the primitive color, and cycle 1 blends it half
/// over the destination `(16, 16, 16)` with `FORCE_BL`.
#[test]
fn two_cycle_memory_read_only_in_cycle_1_blends_like_the_reference() {
    let key = key();
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    // RGB5 (2, 2, 2) = (16, 16, 16), coverage bit set.
    let resident = [0x10u8, 0x85].repeat(key.extent().pixels() as usize);
    // High: two-cycle, both dithers off. Low: cycle 1 M = memory (bit 20),
    // FORCE_BL, CVG_DST_WRAP.
    let other_mode = OtherMode::from_wire((1 << 20) | 0xf0, (1 << 20) | 0x4000 | 0x0100);
    let crate::targets::PrimitiveClip::Visible(completed) = execute_texture_rectangle(
        &candidate,
        other_mode,
        full_rect_draw(),
        tile(),
        &FlatTmem::new(),
        TextureLutMode::Disabled,
        TexrectShading::new(
            // G_CC_PRIMITIVE in both cycles.
            CombineParams::from_wire(0x00FF_FFFF, 0xFFFD_F6FB),
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0xF808_F080),
        ),
        TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0)),
        RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 64, 64),
        resident,
        None,
    )
    .expect("a cycle-1-only memory read is admitted") else {
        panic!("the rectangle covers the target");
    };
    assert_eq!(&completed.device_bytes.device_bytes()[..2], &[0x80, 0x61]);
}

/// One 16x16 YUV16 tile in Manual 13.8 Figure 13.8.6's layout: every pair
/// holds `U=0x80, V=0xff` in low TMEM and `Y=0x80` at the same offset in the
/// high half.
struct YuvTmem;

impl crate::TmemByteSource for YuvTmem {
    fn snapshot(&self) -> crate::TmemSnapshotIdentity {
        crate::TmemByteSource::snapshot(&crate::PhysicalTmemState::try_new().unwrap())
    }

    fn valid_byte(&self, address: u16) -> Option<u8> {
        match address {
            0x000..0x100 => Some(if address % 2 == 0 { 0x80 } else { 0xff }),
            0x800..0x900 => Some(0x80),
            _ => None,
        }
    }
}

fn yuv_tile() -> TexrectTileBinding {
    TexrectTileBinding::try_from_neutral(
        fn64_render::NeutralTileDescriptor {
            format: NeutralImageFormat::Yuv,
            size: NeutralPixelSize::Bits16,
            // 16 texels are 8 chroma pairs: 16 low-TMEM bytes, 2 words a row.
            line_words: 2,
            tmem_word_address: 0,
            palette: 0,
            s_mode: NeutralTileAddressMode::default(),
            mask_s: 0,
            shift_s: 0,
            t_mode: NeutralTileAddressMode::default(),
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

/// The first stored RGBA16 halfword of a one-cycle `TEXEL0` texrect with
/// both dithers off and the given `texture_convert` field.
fn first_texel0_pixel(
    texture_convert: u32,
    tile: TexrectTileBinding,
    tmem: &(impl crate::TmemByteSource + Sync),
) -> Result<[u8; 2], TexrectExecutionError> {
    let key = key();
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let nine_bit = |k: i16| (k as u16) & 0x1ff;
    let constants = crate::CombinerConstantRegisters {
        convert: Some(crate::state::SetConvertState {
            k0: nine_bit(175),
            k1: nine_bit(-43),
            k2: nine_bit(-89),
            k3: nine_bit(222),
            k4: 0,
            k5: 0,
        }),
        ..crate::CombinerConstantRegisters::default()
    };
    let clip = execute_texture_rectangle(
        &candidate,
        OtherMode::from_wire((texture_convert << 9) | 0xf0, 0),
        full_rect_draw(),
        tile,
        tmem,
        TextureLutMode::Disabled,
        TexrectShading::new(
            CombineParams::from_wire(0x0088_7f10, 0x88fc_f279),
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0),
        )
        .with_constants(constants),
        TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0)),
        RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 64, 64),
        vec![0u8; key.extent().pixels() as usize * 2],
        None,
    )?;
    let crate::targets::PrimitiveClip::Visible(completed) = clip else {
        panic!("the rectangle covers the target");
    };
    let bytes = completed.device_bytes.device_bytes();
    Ok([bytes[0], bytes[1]])
}

/// Set Convert's matrix (n64brew *Reality Display Processor/Commands*) with
/// libultra's `G_CV_K0..K3` turns `Y=128, U=128, V=255` into
/// `(255, 39, 128)`, stored as RGBA16 `0xf921`, under `G_TC_CONV` and
/// `G_TC_FILTCONV`. `G_TC_FILT` keeps the raw `(Y, U, V)` = `0x843f`, a
/// reserved mode refuses by name, and a non-YUV tile under `G_TC_CONV`
/// keeps its texel (`RT64-LANE-DIVERGENCES.md` D11).
#[test]
fn a_yuv_texrect_converts_under_tc_conv_and_filtconv_only() {
    assert_eq!(first_texel0_pixel(0, yuv_tile(), &YuvTmem).unwrap(), [0xf9, 0x21]);
    assert_eq!(first_texel0_pixel(5, yuv_tile(), &YuvTmem).unwrap(), [0xf9, 0x21]);
    assert_eq!(first_texel0_pixel(6, yuv_tile(), &YuvTmem).unwrap(), [0x84, 0x3f]);
    assert_eq!(
        first_texel0_pixel(1, yuv_tile(), &YuvTmem),
        Err(TexrectExecutionError::ReservedTextureConvert { mode: 1 })
    );
    assert_eq!(first_texel0_pixel(0, tile(), &FlatTmem::new()).unwrap(), [0xf8, 0x01]);
}
