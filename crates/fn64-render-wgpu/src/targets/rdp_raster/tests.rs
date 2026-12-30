#[cfg(feature = "host-gpu-tests")]
use fn64_render::{
    NeutralImageFormat, NeutralPixelSize, NeutralTileAddressMode, NeutralTileDescriptor,
    NeutralTileSize, RectViewportPixels,
};
use fn64_render_ir::PhysicalMemoryLayout;

use super::cpu::CpuRdpRasterBackend;
use super::{
    ColorDepthSurfaceHandle, DepthSeed, DepthToggle, RdpBatchDepthAttachment, RdpDrawBatch,
    RdpDrawCommand, RdpFillRectOp, RdpRasterBackend, RdpRasterError, ReadbackFence,
    SurfaceResidency, SurfaceSeed, ZBufferKey,
};
#[cfg(feature = "host-gpu-tests")]
use super::session::DepthAttachmentSeed;
#[cfg(feature = "host-gpu-tests")]
use super::{RdpRawTriangleOp, RdpTexRectOp, RdpTriangleTexture, TmemSnapshot};
#[cfg(feature = "host-gpu-tests")]
use crate::combiner::CombineParams;
#[cfg(feature = "host-gpu-tests")]
use crate::raw_dpc::RawTriangle;
use crate::state::{CoverageDestination, DepthMode as StateDepthMode, FillColor, OtherMode};
#[cfg(feature = "host-gpu-tests")]
use crate::state::{Color4, PrimColor, PrimDepth};
#[cfg(feature = "host-gpu-tests")]
use crate::targets::fragment::{TexrectBlendRegisters, TexrectShading, TexrectTileBinding};
#[cfg(feature = "host-gpu-tests")]
use crate::targets::texrect::TexrectDraw;
use crate::targets::{ColorTargetExtent, ColorTargetFormat, ColorTargetKey, RdpScissorRect};
#[cfg(feature = "host-gpu-tests")]
use crate::tmem::{TmemGpuProjection, TMEM_VALIDITY_WORDS};
#[cfg(feature = "host-gpu-tests")]
use crate::TextureLutMode;

fn test_key(width: u32, height: u32, format: ColorTargetFormat) -> ColorTargetKey {
    test_key_at(0x10000, width, height, format)
}

fn test_key_at(addr: u32, width: u32, height: u32, format: ColorTargetFormat) -> ColorTargetKey {
    let layout = PhysicalMemoryLayout::try_new(8 * 1024 * 1024).unwrap();
    ColorTargetKey::try_new(
        layout.address(addr).unwrap(),
        ColorTargetExtent::try_new(width, height).unwrap(),
        format,
    )
    .unwrap()
}

fn test_z_key(addr: u32, width: u32, height: u32) -> ZBufferKey {
    let layout = PhysicalMemoryLayout::try_new(8 * 1024 * 1024).unwrap();
    ZBufferKey::try_new(
        layout.address(addr).unwrap(),
        ColorTargetExtent::try_new(width, height).unwrap(),
    )
    .unwrap()
}

fn fill_other_mode() -> OtherMode {
    // CycleType::Fill = bits 52..53 (high word bits 20..21 = 3).
    OtherMode::from_wire(3 << 20, 0)
}

#[cfg(feature = "host-gpu-tests")]
fn one_cycle_point_other_mode() -> OtherMode {
    // CycleType::OneCycle = 0, TextureFilter::Point = 0,
    // RgbDither::Disabled (high bits 6..7 = 3), AlphaDither::Disabled (high bits 4..5 = 3),
    // CVG_DST_FULL (low bits 8..9 = 2).
    OtherMode::from_wire((3 << 6) | (3 << 4), 2 << 8)
}

#[cfg(feature = "host-gpu-tests")]
fn one_cycle_bilerp_other_mode() -> OtherMode {
    // CycleType::OneCycle = 0, TextureFilter::Bilinear = 2 (high bits 12..13 = 2),
    // RgbDither::Disabled (high bits 6..7 = 3), AlphaDither::Disabled (high bits 4..5 = 3),
    // CVG_DST_FULL.
    OtherMode::from_wire((2 << 12) | (3 << 6) | (3 << 4), 2 << 8)
}

fn full_scissor(width: u32, height: u32) -> RdpScissorRect {
    RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, (width * 4) as u16, (height * 4) as u16)
}

#[cfg(feature = "host-gpu-tests")]
fn combine_tex0_x_prim_one_cycle() -> CombineParams {
    // Second-cycle slice (evaluated in OneCycle):
    // Color: (TEXEL0 - ZERO) * PRIMITIVE + ZERO
    // Alpha: (TEXEL0 - ZERO) * PRIMITIVE + ZERO
    CombineParams::from_wire(
        (1u32 << 5) | 3u32,
        (15u32 << 24) | (1u32 << 21) | (3u32 << 18) | (7u32 << 12) | (7u32 << 6) | 7u32,
    )
}

#[cfg(feature = "host-gpu-tests")]
fn combine_two_cycle_tex0_prim_env() -> CombineParams {
    // Cycle 0: (TEXEL0 - ZERO) * PRIMITIVE + ZERO
    //   low:  A0=1 (bits 20..23), C0=3 (bits 15..19), Aa0=1 (bits 12..14), Ac0=3 (bits 9..11)
    //   high: B0=15 (bits 28..31), D0=7 (bits 15..17), Ab0=7 (bits 12..14? no, Ab0 is bits 12..14 in cycle 1, let's check)
    // Cycle 1: (COMBINED - ZERO) * ENVIRONMENT + ZERO
    //   A1=0 (COMBINED, low bits 5..8), C1=5 (ENVIRONMENT, low bits 0..4), B1=15 (high bits 24..27), D1=7 (high bits 6..8)
    //   Aa1=0 (COMBINED, high bits 21..23), Ac1=5 (ENVIRONMENT, high bits 18..20), Ab1=7 (high bits 12..14), Ad1=7 (high bits 0..2)
    //   Ab0 = high bits 12..14 is cycle 1; cycle 0 alpha B is low bits 12..14? No, let's set cycle 0 alpha = (TEXEL0 - ZERO)*PRIMITIVE + ZERO:
    //   In combiner.rs:
    //     parse_color_a(false) = (low >> 20) & 0xF = 1 (TEXEL0)
    //     parse_color_c(false) = (low >> 15) & 0x1F = 3 (PRIM)
    //     parse_alpha_a(false) = (low >> 12) & 0x7 = 1 (TEXEL0)
    //     parse_alpha_c(false) = (low >> 9) & 0x7 = 3 (PRIM)
    //     parse_color_b(false) = (high >> 28) & 0xF = 15 (ZERO)
    //     parse_color_d(false) = (high >> 15) & 0x7 = 7 (ZERO)
    //     parse_alpha_b(false) = (high >> 12) & 0x7? No: cycle 0 alpha B is (high >> 12) & 7 or (high >> 9) & 7 -> both 7 (ZERO)!
    CombineParams::from_wire(
        (1u32 << 20) | (3u32 << 15) | (1u32 << 12) | (3u32 << 9) | 5u32,
        (15u32 << 28)
            | (15u32 << 24)
            | (5u32 << 18)
            | (7u32 << 15)
            | (7u32 << 12)
            | (7u32 << 9)
            | (7u32 << 6)
            | (7u32 << 3)
            | 7u32,
    )
}

#[cfg(feature = "host-gpu-tests")]
fn make_rgba16_tmem_snapshot(
    width: usize,
    height: usize,
    seed: usize,
) -> (TmemSnapshot, TexrectTileBinding) {
    let mut proj = TmemGpuProjection {
        bytes: [0u8; fn64_render_ir::TMEM_BYTES as usize],
        validity_words: [0u32; TMEM_VALIDITY_WORDS],
    };
    let line_words = (width * 2).div_ceil(8) as u16;
    let row_bytes = usize::from(line_words) * 8;
    for y in 0..height {
        for x in 0..width {
            let r5 = ((x * 3 + y + seed * 7) & 0x1f) as u16;
            let g5 = ((y * 5 + x + seed * 11) & 0x1f) as u16;
            let b5 = (((x ^ y) * 3 + seed * 5) & 0x1f) as u16;
            let a1 = 1u16;
            let px = (r5 << 11) | (g5 << 6) | (b5 << 1) | a1;
            let mut addr = y * row_bytes + x * 2;
            if y % 2 == 1 {
                addr ^= 4;
            }
            let [hi, lo] = px.to_be_bytes();
            proj.bytes[addr] = hi;
            proj.bytes[addr + 1] = lo;
            proj.validity_words[addr / 32] |= 1 << (addr % 32);
            proj.validity_words[(addr + 1) / 32] |= 1 << ((addr + 1) % 32);
        }
    }
    let desc = NeutralTileDescriptor {
        format: NeutralImageFormat::Rgba,
        size: NeutralPixelSize::Bits16,
        line_words,
        tmem_word_address: 0,
        palette: 0,
        t_mode: NeutralTileAddressMode {
            mirror: false,
            clamp: false,
        },
        mask_t: 0,
        shift_t: 0,
        s_mode: NeutralTileAddressMode {
            mirror: false,
            clamp: false,
        },
        mask_s: 0,
        shift_s: 0,
    };
    let size = NeutralTileSize {
        low_s: 0,
        low_t: 0,
        high_s: ((width as u16) - 1) * 4,
        high_t: ((height as u16) - 1) * 4,
    };
    let binding = TexrectTileBinding::try_from_neutral(desc, size).unwrap();
    (TmemSnapshot::new(proj), binding)
}

#[cfg(feature = "host-gpu-tests")]
fn make_ci8_tlut_snapshot(width: usize, height: usize) -> (TmemSnapshot, TexrectTileBinding) {
    let mut proj = TmemGpuProjection {
        bytes: [0u8; fn64_render_ir::TMEM_BYTES as usize],
        validity_words: [0u32; TMEM_VALIDITY_WORDS],
    };
    let line_words = width.div_ceil(8) as u16;
    let row_bytes = usize::from(line_words) * 8;
    for y in 0..height {
        for x in 0..width {
            let index = ((x + y * 3) & 0x0f) as u8;
            let mut addr = y * row_bytes + x;
            if y % 2 == 1 {
                addr ^= 4;
            }
            proj.bytes[addr] = index;
            proj.validity_words[addr / 32] |= 1 << (addr % 32);
        }
    }
    // Quadricated RGBA16 TLUT entries at 0x0800 + index * 8.
    for index in 0..16usize {
        let r5 = ((index * 2) & 0x1f) as u16;
        let g5 = ((31 - index * 2) & 0x1f) as u16;
        let b5 = (((index * 5) + 3) & 0x1f) as u16;
        let px = (r5 << 11) | (g5 << 6) | (b5 << 1) | 1;
        let [hi, lo] = px.to_be_bytes();
        let base = 0x0800 + index * 8;
        for lane in 0..4 {
            let a = base + lane * 2;
            proj.bytes[a] = hi;
            proj.bytes[a + 1] = lo;
            proj.validity_words[a / 32] |= 1 << (a % 32);
            proj.validity_words[(a + 1) / 32] |= 1 << ((a + 1) % 32);
        }
    }
    let desc = NeutralTileDescriptor {
        format: NeutralImageFormat::ColorIndex,
        size: NeutralPixelSize::Bits8,
        line_words,
        tmem_word_address: 0,
        palette: 0,
        t_mode: NeutralTileAddressMode {
            mirror: false,
            clamp: false,
        },
        mask_t: 0,
        shift_t: 0,
        s_mode: NeutralTileAddressMode {
            mirror: false,
            clamp: false,
        },
        mask_s: 0,
        shift_s: 0,
    };
    let size = NeutralTileSize {
        low_s: 0,
        low_t: 0,
        high_s: ((width as u16) - 1) * 4,
        high_t: ((height as u16) - 1) * 4,
    };
    let binding = TexrectTileBinding::try_from_neutral(desc, size).unwrap();
    (TmemSnapshot::new(proj), binding)
}

#[test]
fn rdp_tile_raster_wgsl_validates_with_naga_and_flag_bits_match_rust() {
    use super::gpu;
    let wgsl = crate::shader_manifest::rdp_tile_raster_wgsl();
    let module = naga::front::wgsl::parse_str(&wgsl).expect("rdp_tile_raster_wgsl parses cleanly");
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    validator
        .validate(&module)
        .expect("rdp_tile_raster_wgsl passes naga validation");

    let expected_defs = [
        ("TEXRECT_FLAG_FLIPPED", "1u << 0u", gpu::TEXRECT_FLAG_FLIPPED, 1u32 << 0),
        ("TEXRECT_FLAG_BILERP", "1u << 1u", gpu::TEXRECT_FLAG_BILERP, 1u32 << 1),
        ("TEXRECT_FLAG_CYCLE_SHIFT", "2u", gpu::TEXRECT_FLAG_CYCLE_SHIFT, 2u32),
        (
            "TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD",
            "1u << 4u",
            gpu::TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD,
            1u32 << 4,
        ),
        (
            "TEXRECT_FLAG_ALPHA_CVG_SEL",
            "1u << 5u",
            gpu::TEXRECT_FLAG_ALPHA_CVG_SEL,
            1u32 << 5,
        ),
        (
            "TEXRECT_FLAG_CVG_X_ALPHA",
            "1u << 6u",
            gpu::TEXRECT_FLAG_CVG_X_ALPHA,
            1u32 << 6,
        ),
        ("TEXRECT_FLAG_CVG_DST_SHIFT", "7u", gpu::TEXRECT_FLAG_CVG_DST_SHIFT, 7u32),
        (
            "TEXRECT_FLAG_IMAGE_READ_EN",
            "1u << 9u",
            gpu::TEXRECT_FLAG_IMAGE_READ_EN,
            1u32 << 9,
        ),
        (
            "TEXRECT_FLAG_FORCE_BLEND",
            "1u << 10u",
            gpu::TEXRECT_FLAG_FORCE_BLEND,
            1u32 << 10,
        ),
        ("TEXRECT_FLAG_AA_EN", "1u << 11u", gpu::TEXRECT_FLAG_AA_EN, 1u32 << 11),
        (
            "TEXRECT_FLAG_COLOR_ON_CVG",
            "1u << 12u",
            gpu::TEXRECT_FLAG_COLOR_ON_CVG,
            1u32 << 12,
        ),
        (
            "TEXRECT_FLAG_COPY_RGBA16_ALPHA_BIT",
            "1u << 13u",
            gpu::TEXRECT_FLAG_COPY_RGBA16_ALPHA_BIT,
            1u32 << 13,
        ),
        ("TRI_FLAG_LEFT_MAJOR", "1u << 0u", gpu::TRI_FLAG_LEFT_MAJOR, 1u32 << 0),
        ("TRI_FLAG_HAS_SHADE", "1u << 13u", gpu::TRI_FLAG_HAS_SHADE, 1u32 << 13),
        ("TRI_FLAG_HAS_TEX", "1u << 14u", gpu::TRI_FLAG_HAS_TEX, 1u32 << 14),
        ("TRI_FLAG_PERSPECTIVE", "1u << 15u", gpu::TRI_FLAG_PERSPECTIVE, 1u32 << 15),
        ("TRI_FLAG_Z_CMP", "1u << 16u", gpu::TRI_FLAG_Z_CMP, 1u32 << 16),
        ("TRI_FLAG_Z_UPD", "1u << 17u", gpu::TRI_FLAG_Z_UPD, 1u32 << 17),
        ("TRI_FLAG_Z_SRC_PRIM", "1u << 18u", gpu::TRI_FLAG_Z_SRC_PRIM, 1u32 << 18),
        ("TRI_FLAG_Z_MODE_SHIFT", "19u", gpu::TRI_FLAG_Z_MODE_SHIFT, 19u32),
    ];
    for (name, wgsl_expr, rust_val, expected_val) in expected_defs {
        assert_eq!(rust_val, expected_val, "Rust flag constant {name} drifted");
        let needle = format!("const {name}: u32 = {wgsl_expr};");
        assert!(
            wgsl.contains(&needle),
            "WGSL missing expected flag constant `{needle}`"
        );
    }
}

#[test]
fn rdp_raster_seam_rejects_illegal_states_and_stale_fences() {
    let key = test_key(16, 16, ColorTargetFormat::Rgba16);
    let other_key = test_key(8, 8, ColorTargetFormat::Rgba16);
    let fill_rect = crate::FillRectangle::from_wire_fields(0, 0, 15 * 4, 15 * 4);

    // Fill-cycle bypass hazard (Z_CMP set) is rejected loudly.
    let unsafe_mode = OtherMode::from_wire(3 << 20, 0x0010);
    assert!(matches!(
        RdpFillRectOp::try_new(
            key,
            unsafe_mode,
            FillColor::from_wire(0xffff_ffff),
            fill_rect,
            full_scissor(16, 16),
        ),
        Err(RdpRasterError::UnsafeFillCycleBypass)
    ));

    // Strong types delegate directly to OtherMode typed getters.
    let mode = OtherMode::from_wire(0, (2 << 8) | (1 << 10) | 0x0010);
    let cov_mode = super::CoverageMode::from_other_mode(mode);
    let depth_mode = super::DepthMode::from_other_mode(mode);
    assert_eq!(cov_mode.destination(), CoverageDestination::Full);
    assert_eq!(depth_mode.surface_mode(), StateDepthMode::Interpenetrating);
    assert_eq!(depth_mode.compare(), DepthToggle::Enabled);
    assert_eq!(depth_mode.update(), DepthToggle::Disabled);

    // Fill clipped for 16x16 is rejected from an 8x8 batch at construction time.
    let fill_op = RdpFillRectOp::try_new(
        key,
        fill_other_mode(),
        FillColor::from_wire(0xf801_07c1),
        fill_rect,
        full_scissor(16, 16),
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        RdpDrawBatch::try_new(other_key, vec![RdpDrawCommand::FillRect(fill_op)]),
        Err(RdpRasterError::TargetKeyMismatch { .. })
    ));

    // Stale readback fence and cross-backend handles are rejected loudly.
    let mut cpu_a = CpuRdpRasterBackend::new();
    let mut cpu_b = CpuRdpRasterBackend::new();
    let mut surf: ColorDepthSurfaceHandle = cpu_a
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    assert_eq!(surf.residency(), SurfaceResidency::CpuResident);
    let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(fill_op)]).unwrap();
    assert!(matches!(
        cpu_b.submit_batch(&mut surf, RdpBatchDepthAttachment::None, &batch),
        Err(RdpRasterError::BackendMismatch { .. })
    ));
    let fence1: ReadbackFence = cpu_a
        .submit_batch(&mut surf, RdpBatchDepthAttachment::None, &batch)
        .unwrap()
        .color_fence();
    let fence2: ReadbackFence = cpu_a
        .submit_batch(&mut surf, RdpBatchDepthAttachment::None, &batch)
        .unwrap()
        .color_fence();
    assert!(matches!(
        cpu_a.readback_surface(&surf, fence1),
        Err(RdpRasterError::InvalidReadbackFence { .. })
    ));
    assert!(matches!(
        cpu_b.readback_surface(&surf, fence2),
        Err(RdpRasterError::BackendMismatch { .. })
    ));
    let rb = cpu_a.readback_surface(&surf, fence2).unwrap();
    assert_eq!(rb.bytes.len(), 16 * 16 * 2);

    // Unreconciled and inconsistent seed coverage are rejected loudly.
    let unreconciled = crate::targets::ColorCoverageState::unknown(key.extent());
    assert!(matches!(
        cpu_a.create_surface(
            key,
            SurfaceSeed::Existing {
                bytes: &rb.bytes,
                coverage: &unreconciled,
            },
        ),
        Err(RdpRasterError::UnreconciledSeedCoverage)
    ));
    let mut bad_bytes = rb.bytes.clone();
    bad_bytes[1] ^= 1; // flip visible low bit to disagree with coverage plane
    assert!(matches!(
        cpu_a.create_surface(
            key,
            SurfaceSeed::Existing {
                bytes: &bad_bytes,
                coverage: &rb.coverage,
            },
        ),
        Err(RdpRasterError::InconsistentSeedCoverage { pixel: 0 })
    ));

    // Z-buffer extent mismatch and stale Z fence are rejected loudly.
    let z_wrong_key = test_z_key(0x40000, 8, 8);
    let mut z_wrong_extent = cpu_a
        .create_z_buffer(z_wrong_key, DepthSeed::MaxDepth)
        .unwrap();
    assert_eq!(z_wrong_extent.key(), z_wrong_key);
    assert_eq!(z_wrong_extent.residency(), SurfaceResidency::CpuResident);
    assert!(matches!(
        cpu_a.submit_batch(
            &mut surf,
            RdpBatchDepthAttachment::Bound(&mut z_wrong_extent),
            &batch,
        ),
        Err(RdpRasterError::DepthExtentMismatch { .. })
    ));

    // Empty / fully scissored-away RawTriangle returns Ok(None) even with Fill
    // cycle or missing depth source (valid 0-pixel hardware no-op).
    let empty_tri_words: [u32; 8] = [
        (1u32 << 23) | (10 * 4), // yl = 10
        ((6 * 4) << 16) | (2 * 4), // ym = 6, yh = 2
        (2 << 16) as u32,
        0,
        (2 << 16) as u32,
        0,
        (8 << 16) as u32,
        0,
    ];
    let tri = crate::raw_dpc::RawTriangle::decode_u32_words(0x08, &empty_tri_words).unwrap();
    let empty_scissor = RdpScissorRect::from_wire_quarter_pixels(0, 12 * 4, 12 * 4, 15 * 4, 15 * 4);
    assert!(super::RdpRawTriangleOp::try_new(
        key,
        OtherMode::from_wire(3 << 20, 0x0010), // Fill cycle + Z_CMP with no depth coeffs
        tri.clone(),
        crate::targets::fragment::TexrectShading::new(
            crate::combiner::CombineParams::from_wire(0, 0),
            crate::state::Color4::from_wire(0),
            crate::state::PrimColor::from_wire(0, 0),
        ),
        crate::targets::fragment::TexrectBlendRegisters::default(),
        None,
        None,
        empty_scissor,
    )
    .unwrap()
    .is_none());
}

#[test]
fn cpu_raw_triangle_inter_wrap_fragment_failing_the_alpha_compare_is_discarded() {
    // An in-front, `farther` ZMODE_INTER fragment whose alpha fails
    // `G_AC_THRESHOLD` is discarded whatever `IM_RD` is.
    let key = test_key(16, 16, ColorTargetFormat::Rgba16);
    let tri_words: [u32; 8] = [
        (1u32 << 23) | (10 * 4),
        ((6 * 4) << 16) | (2 * 4),
        (2 << 16) as u32,
        0,
        (2 << 16) as u32,
        0,
        (8 << 16) as u32,
        0,
    ];
    let tri = crate::raw_dpc::RawTriangle::decode_u32_words(0x08, &tri_words).unwrap();
    // Combined = primitive color; primitive alpha 0x80.
    let (ca, cb, cc, cd) = (8u32, 8u32, 16u32, 3u32);
    let (aa, ab, ac, ad) = (7u32, 7u32, 7u32, 3u32);
    let combine = crate::combiner::CombineParams::from_wire(
        (ca << 5) | cc,
        (cb << 24) | (cd << 6) | (aa << 21) | (ab << 3) | (ac << 18) | ad,
    );
    let run = |image_read: u32| {
        // ZMODE_INTER + G_ZS_PRIM + Z_CMP + Z_UPD + G_AC_THRESHOLD (1).
        let mode = OtherMode::from_wire(0, (1 << 10) | (1 << 2) | 0x0010 | 0x0020 | 1 | image_read);
        let op = super::RdpRawTriangleOp::try_new(
            key,
            mode,
            tri.clone(),
            crate::targets::fragment::TexrectShading::new(
                combine,
                crate::state::Color4::from_wire(0),
                crate::state::PrimColor::from_wire(0, 0xffff_ff80),
            ),
            // Blend color alpha 0xff: primitive alpha 0x80 fails the compare.
            crate::targets::fragment::TexrectBlendRegisters::new(
                crate::state::Color4::from_wire(0xff),
                crate::state::Color4::from_wire(0),
            ),
            None,
            Some(crate::state::PrimDepth::from_wire((0x1fff << 16) | 0x10)),
            full_scissor(16, 16),
        )
        .unwrap()
        .expect("the triangle covers pixels");
        let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::RawTriangle(op)]).unwrap();
        let mut cpu = CpuRdpRasterBackend::new();
        let mut surf = cpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut z = cpu
            .create_z_buffer(test_z_key(0x40000, 16, 16), DepthSeed::MaxDepth)
            .unwrap();
        cpu.submit_batch(&mut surf, RdpBatchDepthAttachment::Bound(&mut z), &batch)
            .map(|fences| cpu.readback_surface(&surf, fences.color_fence()).unwrap())
    };
    for image_read in [0, 1 << 6] {
        let discarded = run(image_read).expect("the failing compare discards the fragment");
        assert!(discarded.coverage.cells().iter().all(|&cell| cell == 8));
        assert!(discarded.bytes.chunks(2).all(|px| px == [0x00, 0x01]));
    }
}

#[test]
fn cpu_raw_triangle_two_cycle_memory_read_only_in_cycle_1_blends_like_the_reference() {
    // With `IM_RD` clear, a memory read only in cycle 1 is admitted and
    // stores the value `fn64-render-reference` stores
    // (`two_cycle_memory_read_only_in_cycle_1_blends_like_one_cycle`); cycle 0
    // produces the same composite when cycle 1 passes it through.
    let key = test_key(16, 16, ColorTargetFormat::Rgba16);
    let tri_words: [u32; 8] = [
        (1u32 << 23) | (10 * 4),
        ((6 * 4) << 16) | (2 * 4),
        (2 << 16) as u32,
        0,
        (2 << 16) as u32,
        0,
        (8 << 16) as u32,
        0,
    ];
    let tri = crate::raw_dpc::RawTriangle::decode_u32_words(0x08, &tri_words).unwrap();
    // RGB5 (2, 2, 2) = (16, 16, 16), coverage bit set, full stored coverage.
    let seed = [0x10u8, 0x85].repeat(16 * 16);
    let mut coverage = crate::targets::ColorCoverageState::unknown(key.extent());
    for pixel in 0..16 * 16 {
        coverage.set_exact(pixel, crate::coverage::Coverage::FULL);
    }
    let run = |memory_bit: u32| {
        // Two-cycle, both dithers off; FORCE_BL, CVG_DST_WRAP.
        let mode = OtherMode::from_wire((1 << 20) | 0xf0, memory_bit | 0x4000 | 0x0100);
        let op = super::RdpRawTriangleOp::try_new(
            key,
            mode,
            tri.clone(),
            crate::targets::fragment::TexrectShading::new(
                // G_CC_PRIMITIVE in both cycles.
                crate::combiner::CombineParams::from_wire(0x00FF_FFFF, 0xFFFD_F6FB),
                crate::state::Color4::from_wire(0),
                crate::state::PrimColor::from_wire(0, 0xF808_F080),
            ),
            crate::targets::fragment::TexrectBlendRegisters::default(),
            None,
            None,
            full_scissor(16, 16),
        )
        .unwrap()
        .expect("the triangle covers pixels");
        let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::RawTriangle(op)]).unwrap();
        let mut cpu = CpuRdpRasterBackend::new();
        let mut surf = cpu
            .create_surface(
                key,
                SurfaceSeed::Existing {
                    bytes: &seed,
                    coverage: &coverage,
                },
            )
            .unwrap();
        cpu.submit_batch(&mut surf, RdpBatchDepthAttachment::None, &batch)
            .map(|fences| cpu.readback_surface(&surf, fences.color_fence()).unwrap())
    };
    // Cycle 1 M = memory (bit 20).
    let blended = run(1 << 20).expect("a cycle-1-only memory read is admitted");
    let at = |x: usize, y: usize| {
        let i = (y * 16 + x) * 2;
        u16::from_be_bytes([blended.bytes[i], blended.bytes[i + 1]])
    };
    assert_eq!(at(4, 3), 0x8061);
    assert_eq!(at(12, 12), 0x1085);
    // Both placements composite once against the same destination.
    assert_eq!(run(1 << 22).unwrap().bytes, blended.bytes);
}

#[cfg(feature = "host-gpu-tests")]
fn request_host_gpu_device() -> (wgpu::Device, wgpu::Queue) {
    let renderer = match pollster::block_on(
        crate::targets::UninitializedTrianglePipeline::new(crate::HeadlessBackend::AnyNative)
            .request(),
    )
    .expect("host GPU adapter available")
    {
        crate::targets::TrianglePipelineDeviceOutcome::Ready(r) => r,
        crate::targets::TrianglePipelineDeviceOutcome::NoAdapter(n) => {
            panic!("host-gpu-tests requires an adapter: {n:?}")
        }
    };
    (renderer.device().clone(), renderer.queue().clone())
}

#[test]
fn field_fill_preserves_disabled_rows_and_hidden_coverage() {
    let key = test_key(4, 5, ColorTargetFormat::Rgba16);
    let op = RdpFillRectOp::try_new(
        key,
        fill_other_mode(),
        FillColor::from_wire(0xf800_f800),
        crate::FillRectangle::from_wire_fields(0, 0, 12, 16),
        RdpScissorRect::from_wire_quarter_pixels(2, 0, 0, 16, 20),
    ).unwrap().unwrap();
    assert!(!op.rect().covers(key.extent()));
    let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(op)]).unwrap();
    let mut cpu = CpuRdpRasterBackend::new();
    let mut surface = cpu.create_surface(key, SurfaceSeed::ZeroedFullCoverage).unwrap();
    let fence = cpu.submit_batch(&mut surface, RdpBatchDepthAttachment::None, &batch)
        .unwrap().color_fence();
    let result = cpu.readback_surface(&surface, fence).unwrap();
    for y in 0..5 {
        // Full coverage contributes the visible low bit to the untouched rows.
        let (pixel, coverage) = if y % 2 == 0 { ([0xf8, 0], 1) } else { ([0, 1], 8) };
        assert_eq!(&result.bytes[y * 8..][..8], &pixel.repeat(4));
        assert_eq!(&result.coverage.cells()[y * 4..][..4], &[coverage; 4]);
    }
}

#[test]
fn intensity_fill_restarts_byte_phase_on_odd_width_rows() {
    let key = test_key(5, 2, ColorTargetFormat::Index8);
    let op = RdpFillRectOp::try_new(
        key,
        fill_other_mode(),
        FillColor::from_wire(0x1234_5678),
        crate::FillRectangle::from_wire_fields(0, 0, 16, 4),
        full_scissor(5, 2),
    )
    .unwrap()
    .unwrap();
    let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(op)]).unwrap();
    let mut cpu = CpuRdpRasterBackend::new();
    let mut surface = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let fence = cpu
        .submit_batch(&mut surface, RdpBatchDepthAttachment::None, &batch)
        .unwrap()
        .color_fence();
    let result = cpu.readback_surface(&surface, fence).unwrap();
    assert_eq!(&result.bytes[..], &[0x12, 0x34, 0x56, 0x78, 0x12].repeat(2));
    assert_eq!(result.coverage.cells(), &[8; 10]);
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn gpu_and_cpu_fill_match_production_execute_fill_rectangle_bit_exact() {
    use super::gpu::GpuRdpRasterBackend;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();

    // Color 0xf801_07c0 has RGBA32 alpha byte 0xc0 (low 5 bits = 0 -> expand_five = 0x00,
    // stored coverage = 6 -> count = 7), verifying parity with `decode_fill_cycle_pixel`.
    for format in [ColorTargetFormat::Rgba16, ColorTargetFormat::Rgba32] {
        let key = test_key(16, 12, format);
        let fill_color = FillColor::from_wire(0xf801_07c0);
        let rect = crate::FillRectangle::from_wire_fields(0, 0, 15 * 4, 11 * 4);
        let scissor = full_scissor(16, 12);

        let fill_op = RdpFillRectOp::try_new(key, fill_other_mode(), fill_color, rect, scissor)
            .unwrap()
            .unwrap();
        let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(fill_op)]).unwrap();

        let mut cpu_surf = cpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut gpu_surf = gpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let cpu_f = cpu
            .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap()
            .color_fence();
        let gpu_f = gpu
            .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap()
            .color_fence();
        let cpu_rb = cpu.readback_surface(&cpu_surf, cpu_f).unwrap();
        let gpu_rb = gpu.readback_surface(&gpu_surf, gpu_f).unwrap();

        // Compare directly against `fill::decode_fill_cycle_pixel`.
        let bpp = format.bytes_per_pixel() as usize;
        for y in 0..12u32 {
            for x in 0..16u32 {
                let idx = (y * 16 + x) as usize;
                let expected = crate::targets::fill::decode_fill_cycle_pixel(fill_color, format, x);
                let got_cpu = &cpu_rb.bytes[idx * bpp..(idx + 1) * bpp];
                let got_gpu = &gpu_rb.bytes[idx * bpp..(idx + 1) * bpp];
                assert_eq!(got_gpu, got_cpu, "GPU vs CPU mismatch at ({x},{y}) {format:?}");
                if format == ColorTargetFormat::Rgba32 {
                    assert_eq!(
                        got_cpu,
                        &[expected.red, expected.green, expected.blue, expected.alpha],
                        "RGBA32 FillRect diverged from decode_fill_cycle_pixel at ({x},{y})"
                    );
                    assert_eq!(cpu_rb.coverage.cells()[idx], 7);
                    assert_eq!(gpu_rb.coverage.cells()[idx], 7);
                }
            }
        }
    }
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn gpu_rdp_raster_backend_matches_cpu_oracle_bit_exact_fill_and_texrect() {
    use super::gpu::GpuRdpRasterBackend;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();

    let (tmem0, tile0) = make_rgba16_tmem_snapshot(8, 8, 1);
    let (tmem1, tile1) = make_rgba16_tmem_snapshot(8, 8, 2);
    let (tmem_ci8, tile_ci8) = make_ci8_tlut_snapshot(8, 8);

    for format in [ColorTargetFormat::Rgba16, ColorTargetFormat::Rgba32] {
        let key = test_key(32, 24, format);
        let mut cpu_surf = cpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut gpu_surf = gpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        assert_eq!(gpu_surf.residency(), SurfaceResidency::GpuResident);

        // 1. Full-screen FillRectangle
        let bg_fill = RdpFillRectOp::try_new(
            key,
            fill_other_mode(),
            FillColor::from_wire(0xf801_07d0),
            crate::FillRectangle::from_wire_fields(0, 0, 31 * 4, 23 * 4),
            full_scissor(32, 24),
        )
        .unwrap()
        .unwrap();

        // 2. Overlapping partial FillRectangle clipped by scissor
        let accent_fill = RdpFillRectOp::try_new(
            key,
            fill_other_mode(),
            FillColor::from_wire(0x003f_ffff),
            crate::FillRectangle::from_wire_fields(4 * 4, 2 * 4, 20 * 4, 16 * 4),
            RdpScissorRect::from_wire_quarter_pixels(0, 6 * 4, 4 * 4, 18 * 4, 14 * 4),
        )
        .unwrap()
        .unwrap();

        // 3. Copy-cycle TextureRectangle with AlphaCompare::Threshold (exercises RGBA32 Copy alpha)
        let copy_draw = TexrectDraw::try_from_viewport_and_texcoords(
            RectViewportPixels {
                left: -2,
                top: -1,
                right: 6,
                bottom: 7,
            },
            [0.0, 0.0],
            [8.0, 8.0],
        )
        .unwrap();
        let copy_texrect = RdpTexRectOp::try_new(
            OtherMode::from_wire(2 << 20, 1), // Copy + AlphaCompare::Threshold
            copy_draw,
            crate::targets::TexrectTileBindings::single(tile0),
            tmem0.clone(),
            TextureLutMode::Disabled,
            TexrectShading::new(
                CombineParams::from_wire(0, 0),
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0),
            ),
            {
                let mut regs = TexrectBlendRegisters::default();
                regs.blend_color = Color4::from_wire(0x0000_0080);
                regs
            },
            Some(full_scissor(32, 24)),
        )
        .unwrap();

        // 4. OneCycle TextureRectangle with TEXEL0 * PRIM + Bilinear (overlapping accent_fill)
        let one_draw = TexrectDraw::try_from_viewport_and_texcoords(
            RectViewportPixels {
                left: 12,
                top: 4,
                right: 28,
                bottom: 20,
            },
            [0.0, 0.0],
            [8.0, 8.0],
        )
        .unwrap();
        let one_texrect = RdpTexRectOp::try_new(
            one_cycle_bilerp_other_mode(),
            one_draw,
            crate::targets::TexrectTileBindings::single(tile1),
            tmem1.clone(), // distinct TmemSnapshot -> exercises tmem_state_index > 0!
            TextureLutMode::Disabled,
            TexrectShading::new(
                combine_tex0_x_prim_one_cycle(),
                Color4::from_wire(0),
                PrimColor::from_wire(0, (200u32 << 24) | (160u32 << 16) | (240u32 << 8) | 255u32),
            ),
            TexrectBlendRegisters::default(),
            Some(full_scissor(32, 24)),
        )
        .unwrap();

        // 5. TwoCycle TextureRectangle with CI8 TLUT + wire gradients + flipped axes (overlapping one_texrect)
        let flipped_draw = TexrectDraw::try_from_viewport_and_texcoords(
            RectViewportPixels {
                left: 14,
                top: 6,
                right: 24,
                bottom: 16,
            },
            [0.0, 0.0],
            [8.0, 8.0],
        )
        .unwrap()
        .with_wire_gradients(1 << 10, 1 << 10, false)
        .with_flipped_axes();
        let two_cycle_mode = OtherMode::from_wire(
            (1u32 << 20) | (2u32 << 14) | (3u32 << 4), // TwoCycle, TLUT=Rgba16, AlphaDither=Disabled
            2 << 8,
        );
        let two_cycle_texrect = RdpTexRectOp::try_new(
            two_cycle_mode,
            flipped_draw,
            crate::targets::TexrectTileBindings::single(tile_ci8),
            tmem_ci8.clone(), // 3rd distinct TMEM snapshot (TLUT)
            TextureLutMode::Rgba16,
            TexrectShading::new(
                combine_two_cycle_tex0_prim_env(),
                Color4::from_wire((180u32 << 24) | (220u32 << 16) | (140u32 << 8) | 255u32),
                PrimColor::from_wire(0, (240u32 << 24) | (200u32 << 16) | (160u32 << 8) | 255u32),
            ),
            TexrectBlendRegisters::default(),
            Some(full_scissor(32, 24)),
        )
        .unwrap();

        let lod_draw = TexrectDraw::try_from_viewport_and_texcoords(
            RectViewportPixels {
                left: 2,
                top: 14,
                right: 10,
                bottom: 22,
            },
            [0.0, 0.0],
            [8.0, 8.0],
        )
        .unwrap();
        // Clamp LOD makes both inputs read the one physical binding.
        // RGB = (TEXEL1 - ZERO) * TEXEL1_ALPHA + TEXEL0.
        let lod_texrect = RdpTexRectOp::try_new(
            OtherMode::from_wire((1 << 16) | 0xf0, 2 << 8),
            lod_draw,
            crate::targets::TexrectTileBindings::single(tile0),
            tmem0.clone(),
            TextureLutMode::Disabled,
            TexrectShading::new(
                CombineParams::from_wire(
                    (2 << 5) | 9,
                    (15 << 24) | (2 << 21) | (6 << 18) | (1 << 6) | (7 << 3) | 7,
                ),
                Color4::from_wire(0),
                PrimColor::from_wire(0x80, 0),
            ),
            TexrectBlendRegisters::default(),
            Some(full_scissor(32, 24)),
        )
        .unwrap();
        assert_eq!(lod_texrect.tile(), Some(tile0));
        assert_eq!(lod_texrect.tile1(), Some(tile0));

        let batch = RdpDrawBatch::try_new(
            key,
            vec![
                RdpDrawCommand::FillRect(bg_fill),
                RdpDrawCommand::FillRect(accent_fill),
                RdpDrawCommand::TexRect(copy_texrect),
                RdpDrawCommand::TexRect(one_texrect),
                RdpDrawCommand::TexRect(two_cycle_texrect),
                RdpDrawCommand::TexRect(lod_texrect),
            ],
        )
        .unwrap();

        let waits_before = gpu.sync_wait_total();
        let cpu_fence = cpu
            .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap()
            .color_fence();
        let gpu_fence = gpu
            .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap()
            .color_fence();
        assert_eq!(gpu.sync_wait_total(), waits_before);
        assert!(gpu.gpu_color_cov_buffer(&gpu_surf).is_ok());

        // Lazy readback triggers 1 poll on first read, 0 polls on cached repeat read.
        let cpu_rb = cpu.readback_surface(&cpu_surf, cpu_fence).unwrap();
        let gpu_rb = gpu.readback_surface(&gpu_surf, gpu_fence).unwrap();
        assert_eq!(gpu.sync_wait_total(), waits_before + 1);
        let gpu_rb_cached = gpu.readback_surface(&gpu_surf, gpu_fence).unwrap();
        assert_eq!(gpu.sync_wait_total(), waits_before + 1);
        assert_eq!(gpu_rb_cached, gpu_rb);

        // GPU stale fence rejection + cross-backend handle rejection.
        let gpu_fence2 = gpu
            .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap()
            .color_fence();
        assert!(matches!(
            gpu.readback_surface(&gpu_surf, gpu_fence),
            Err(RdpRasterError::InvalidReadbackFence { .. })
        ));
        assert!(matches!(
            gpu.readback_surface(&cpu_surf, gpu_fence2),
            Err(RdpRasterError::BackendMismatch { .. })
        ));

        assert_eq!(
            gpu_rb.bytes, cpu_rb.bytes,
            "GPU RDP tile rasterizer bytes diverged from CPU oracle for {format:?}"
        );
        assert_eq!(
            gpu_rb.coverage.cells(),
            cpu_rb.coverage.cells(),
            "GPU RDP tile rasterizer coverage diverged from CPU oracle for {format:?}"
        );
    }
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn gpu_texrect_lod_requires_an_invariant_detail_pair() {
    let (device, queue) = request_host_gpu_device();
    let mut gpu = super::gpu::GpuRdpRasterBackend::new(device, queue);
    let key = test_key(32, 1, ColorTargetFormat::Rgba16);
    let (tmem, tile) = make_rgba16_tmem_snapshot(32, 1, 1);
    let draw = TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels { left: 0, top: 0, right: 32, bottom: 1 },
        [0.0, 0.0],
        [32.0, 1.0],
    ).unwrap();
    // Equal descriptors isolate the LOD guard from the single-sampler guard.
    for (ds, dt, invariant) in [(1023, 0, false), (1000, 0, false), (1000, 1024, true)] {
        let op = RdpTexRectOp::try_new(
            OtherMode::from_wire((1 << 16) | (2 << 17) | 0xf0, 2 << 8),
            draw.with_wire_gradients(ds, dt, false),
            crate::targets::TexrectTileBindings::new(Some(tile), Some(tile)),
            tmem.clone(),
            TextureLutMode::Disabled,
            TexrectShading::new(
                combine_tex0_x_prim_one_cycle(),
                Color4::from_wire(0),
                PrimColor::from_wire(0, u32::MAX),
            ),
            TexrectBlendRegisters::default(),
            Some(full_scissor(32, 1)),
        ).unwrap();
        let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(op)]).unwrap();
        let mut surface = gpu.create_surface(key, SurfaceSeed::ZeroedFullCoverage).unwrap();
        let result = gpu.submit_batch(&mut surface, RdpBatchDepthAttachment::None, &batch);
        if invariant {
            let fence = result.unwrap().color_fence();
            gpu.readback_surface(&surface, fence).unwrap();
        } else {
            assert!(matches!(
                result,
                Err(RdpRasterError::GpuUnsupported(reason)) if reason.contains("per-pixel detail LOD")
            ));
        }
    }
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn reversed_clamp_filtered_triangle_mirrors_the_endpoint_on_gpu() {
    let (device, queue) = request_host_gpu_device();
    let mut gpu = super::gpu::GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let key = test_key(8, 8, ColorTargetFormat::Rgba16);
    let (tmem, _) = make_rgba16_tmem_snapshot(8, 8, 1);
    let mut descriptor = crate::targets::POWER_ON_NEUTRAL_TILE.0;
    descriptor.format = NeutralImageFormat::Rgba;
    descriptor.size = NeutralPixelSize::Bits16;
    descriptor.line_words = 2;
    descriptor.s_mode = NeutralTileAddressMode {
        mirror: true,
        clamp: true,
    };
    descriptor.mask_s = 2;
    let tile = TexrectTileBinding::try_from_neutral(
        descriptor,
        fn64_render::NeutralTileSize {
            low_s: 0xff0,
            high_s: 4,
            low_t: 0,
            high_t: 28,
        },
    )
    .unwrap();
    let mode = one_cycle_bilerp_other_mode();
    let tri = make_test_raw_triangle(
        0x0a,
        true,
        0,
        4,
        8,
        0,
        8,
        8,
        0,
        0,
        0,
        None,
        Some(([48 << 16, 0, 0], [0; 3], [0; 3])),
        None,
    );
    let op = RdpRawTriangleOp::try_new(
        key,
        mode,
        tri,
        TexrectShading::new(
            combine_tex0_x_prim_one_cycle(),
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0xffff_ffff),
        ),
        TexrectBlendRegisters::default(),
        Some(RdpTriangleTexture::new(tile, tmem, mode)),
        None,
        full_scissor(8, 8),
    )
    .unwrap()
    .unwrap();
    let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::RawTriangle(op)]).unwrap();
    let mut gs = gpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut cs = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let gf = gpu
        .submit_batch(&mut gs, RdpBatchDepthAttachment::None, &batch)
        .unwrap();
    let actual = gpu.readback_surface(&gs, gf.color_fence()).unwrap();
    let cf = cpu
        .submit_batch(&mut cs, RdpBatchDepthAttachment::None, &batch)
        .unwrap();
    let host = cpu.readback_surface(&cs, cf.color_fence()).unwrap();
    assert_eq!(actual.bytes, host.bytes);
    assert_eq!(actual.coverage.cells(), host.coverage.cells());
    // S=1.5 clamps to 5. Mirror with mask 2 selects texel (2,0), fraction zero.
    let expected = (13u16 << 11) | (13 << 6) | (11 << 1) | 1;
    assert_eq!(&actual.bytes[36..38], &expected.to_be_bytes());
    gpu.release_surface(gs).unwrap();
    cpu.release_surface(cs).unwrap();
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn reversed_clamp_rasterizes_point_and_filtered_rectangles_on_gpu() {
    let (tmem, normal) = make_rgba16_tmem_snapshot(8, 8, 1);
    let coord = |v| crate::TileCoordinate::try_new(v).unwrap();
    let reversed = TexrectTileBinding::new(
        normal.descriptor(),
        crate::TileSize::from_coordinates(coord(0xff0), coord(0xff8), coord(4), coord(8)),
    );
    check_reversed_rectangles(tmem, reversed, |x, y| {
        // Input increments by half a texel. S reaches 1 at column 2 and
        // T reaches 2 at row 4. The synthetic source then selects (5,4).
        let u = if x < 2 { 0 } else { 5u16 };
        let v = if y < 4 { 0 } else { 4u16 };
        ((3 * u + v + 7) << 11)
            | (((5 * v + u + 11) & 31) << 6)
            | ((((u ^ v) * 3 + 5) & 31) << 1)
            | 1
    });
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn reversed_clamp_gpu_exposes_zero_weight_neighbors() {
    // The three-nearest filter can assign zero weight to these taps.
    // Check the production shader's addressed cell before interpolation.
    let (device, queue) = request_host_gpu_device();
    let source = [
        crate::shader_manifest::TMEM_SAMPLE_WGSL,
        r#"
@group(0) @binding(0) var<storage, read_write> taps: array<vec4<u32>, 5>;
@compute @workgroup_size(1)
fn inspect_taps(@builtin(global_invocation_id) id: vec3<u32>) {
    var tile: TileBindingParams;
    tile.low_s = 4u;
    tile.low_t = 4u;
    tile.mask_s = 11u;
    tile.mask_t = 11u;
    tile.mode_s_clamp = 1u;
    tile.mode_t_clamp = 1u;
    var raw = 0i;
    switch id.x {
        case 1u: { tile.mode_s_mirror = 1u; tile.mode_t_mirror = 1u; }
        case 2u: { tile.mask_t = 0u; }
        case 3u: { tile.mode_s_clamp = 0u; tile.mode_t_clamp = 0u; }
        case 4u: {
            tile.low_s = 0u; tile.low_t = 0u;
            tile.high_s = 4092u; tile.high_t = 4092u;
            raw = 511i * 32i;
        }
        default: {}
    }
    let cell = address_texture_cell_wgsl(tile, raw, raw);
    taps[id.x] = vec4<u32>(cell.s0, cell.s1, cell.t0, cell.t1);
}
"#,
    ]
    .concat();
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &module,
        entry_point: Some("inspect_taps"),
        compilation_options: Default::default(),
        cache: None,
    });
    let expected: [[u32; 4]; 5] = [
        [1023, 0, 255, 0],
        [1023, 1023, 255, 255],
        [1023, 0, 255, 256],
        [2047, 0, 2047, 0],
        [511, 512, 511, 512],
    ];
    let result = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: std::mem::size_of_val(&expected) as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: result.as_entire_binding(),
        }],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(expected.len() as u32, 1, 1);
    }
    queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    wgpu::util::DownloadBuffer::read_buffer(&device, &queue, &result.slice(..), move |buf| {
        tx.send(buf).unwrap();
    });
    let timeout = std::time::Duration::from_secs(30);
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(timeout),
        })
        .unwrap();
    let bytes = rx.recv_timeout(timeout).unwrap().unwrap();
    let observed = bytes
        .chunks_exact(4)
        .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(observed, expected.as_flattened());
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn reversed_clamp_t_chooses_the_low_row_on_gpu() {
    let mut proj = TmemGpuProjection {
        bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
        validity_words: [u32::MAX; TMEM_VALIDITY_WORDS],
    };
    proj.bytes[..2].copy_from_slice(&0xf801u16.to_be_bytes());
    proj.bytes[0x800..0x802].copy_from_slice(&0x003fu16.to_be_bytes());
    let mut desc = crate::targets::POWER_ON_NEUTRAL_TILE.0;
    desc.format = NeutralImageFormat::Rgba;
    desc.size = NeutralPixelSize::Bits16;
    desc.line_words = 1;
    desc.t_mode.clamp = true;
    desc.mask_t = 9;
    let tile = TexrectTileBinding::try_from_neutral(
        desc,
        NeutralTileSize {
            low_s: 0,
            high_s: 0,
            low_t: 0xc00,
            high_t: 0,
        },
    )
    .unwrap();
    // The masked endpoint is 256. Row zero is red, row 256 is blue.
    check_reversed_rectangles(TmemSnapshot::new(proj), tile, |_, _| 0xf801);
}

#[cfg(feature = "host-gpu-tests")]
fn check_reversed_rectangles(
    tmem: TmemSnapshot,
    reversed: TexrectTileBinding,
    pixel: impl Fn(usize, usize) -> u16,
) {
    let (device, queue) = request_host_gpu_device();
    let mut gpu = super::gpu::GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let key = test_key(8, 8, ColorTargetFormat::Rgba16);
    for mode in [one_cycle_point_other_mode(), one_cycle_bilerp_other_mode()] {
        let draw = TexrectDraw::try_from_viewport_and_texcoords(
            RectViewportPixels {
                left: 0,
                top: 0,
                right: 8,
                bottom: 8,
            },
            [0.0, 0.0],
            [4.0, 4.0],
        )
        .unwrap();
        let op = RdpTexRectOp::try_new(
            mode,
            draw,
            crate::targets::TexrectTileBindings::single(reversed),
            tmem.clone(),
            TextureLutMode::Disabled,
            TexrectShading::new(
                combine_tex0_x_prim_one_cycle(),
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0xffff_ffff),
            ),
            TexrectBlendRegisters::default(),
            Some(full_scissor(8, 8)),
        )
        .unwrap();
        let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(op)]).unwrap();
        let mut gs = gpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut cs = cpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let gf = gpu
            .submit_batch(&mut gs, RdpBatchDepthAttachment::None, &batch)
            .unwrap();
        let actual = gpu.readback_surface(&gs, gf.color_fence()).unwrap();
        let cf = cpu
            .submit_batch(&mut cs, RdpBatchDepthAttachment::None, &batch)
            .unwrap();
        let host = cpu.readback_surface(&cs, cf.color_fence()).unwrap();
        assert_eq!(actual.bytes, host.bytes);
        assert_eq!(actual.coverage.cells(), host.coverage.cells());
        for y in 0..8 {
            for x in 0..8 {
                let expected = pixel(x, y);
                let idx = (y * 8 + x) * 2;
                assert_eq!(
                    &actual.bytes[idx..idx + 2],
                    &expected.to_be_bytes(),
                    "at {x},{y}"
                );
            }
        }
        gpu.release_surface(gs).unwrap();
        cpu.release_surface(cs).unwrap();
    }
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn gpu_rdp_raster_backend_matches_cpu_coverage_modes_and_sticky_errors() {
    use super::gpu::GpuRdpRasterBackend;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let (tmem, tile) = make_rgba16_tmem_snapshot(8, 8, 3);

    // Test image_read ON & OFF, color_on_cvg, CoverageDestination::{Clamp, Wrap, Full, Save},
    // cvg_x_alpha, alpha_cvg_sel, AlphaCompare::Threshold on both RGBA16 and RGBA32.
    for format in [ColorTargetFormat::Rgba16, ColorTargetFormat::Rgba32] {
        for image_read_bit in [0u32, 1u32 << 6] {
            for color_on_cvg_bit in [0u32, 1u32 << 7] {
                let key = test_key(16, 16, format);
                let pixels = key.extent().pixels() as usize;
                let bpp = format.bytes_per_pixel() as usize;
                let mut seed_bytes = vec![0u8; pixels * bpp];
                let mut seed_cov = crate::targets::ColorCoverageState::unknown(key.extent());
                for i in 0..pixels {
                    let cov = crate::coverage::Coverage::new(((i % 8) + 1) as u8);
                    seed_cov.set_exact(i, cov);
                    if format == ColorTargetFormat::Rgba16 {
                        let hw: u16 = (0x1234 & !1) | u16::from((cov.stored() >> 2) & 1);
                        seed_bytes[i * 2..i * 2 + 2].copy_from_slice(&hw.to_be_bytes());
                    } else {
                        let a = (cov.stored() << 5) | 0x10;
                        seed_bytes[i * 4..i * 4 + 4].copy_from_slice(&[0x22, 0x44, 0x66, a]);
                    }
                }
                let mut cpu_surf = cpu
                    .create_surface(
                        key,
                        SurfaceSeed::Existing {
                            bytes: &seed_bytes,
                            coverage: &seed_cov,
                        },
                    )
                    .unwrap();
                let mut gpu_surf = gpu
                    .create_surface(
                        key,
                        SurfaceSeed::Existing {
                            bytes: &seed_bytes,
                            coverage: &seed_cov,
                        },
                    )
                    .unwrap();

                let mut cmds = Vec::new();
                for (idx, cvg_dst_bits) in [0u32, 1, 2, 3].into_iter().enumerate() {
                    let low = 1u32
                        | image_read_bit
                        | color_on_cvg_bit
                        | (cvg_dst_bits << 8)
                        | (1u32 << 12)
                        | (1u32 << 13);
                    let high = 3u32 << 4;
                    let mode = OtherMode::from_wire(high, low);
                    let left = (idx as i32) * 4;
                    let draw = TexrectDraw::try_from_viewport_and_texcoords(
                        RectViewportPixels {
                            left,
                            top: 0,
                            right: left + 4,
                            bottom: 16,
                        },
                        [0.0, 0.0],
                        [8.0, 8.0],
                    )
                    .unwrap();
                    let op = RdpTexRectOp::try_new(
                        mode,
                        draw,
                        crate::targets::TexrectTileBindings::single(tile),
                        tmem.clone(),
                        TextureLutMode::Disabled,
                        TexrectShading::new(
                            combine_tex0_x_prim_one_cycle(),
                            Color4::from_wire(0),
                            PrimColor::from_wire(
                                0,
                                (180u32 << 24) | (120u32 << 16) | (90u32 << 8) | 128u32,
                            ),
                        ),
                        {
                            let mut regs = TexrectBlendRegisters::default();
                            regs.blend_color = Color4::from_wire(0x0000_0040);
                            regs
                        },
                        Some(full_scissor(16, 16)),
                    )
                    .unwrap();
                    cmds.push(RdpDrawCommand::TexRect(op));
                }

                let batch = RdpDrawBatch::try_new(key, cmds).unwrap();
                let cpu_fence = cpu
                    .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::None, &batch)
                    .unwrap()
                    .color_fence();
                let gpu_fence = gpu
                    .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::None, &batch)
                    .unwrap()
                    .color_fence();
                let cpu_rb = cpu.readback_surface(&cpu_surf, cpu_fence).unwrap();
                let gpu_rb = gpu.readback_surface(&gpu_surf, gpu_fence).unwrap();
                assert_eq!(
                    gpu_rb.bytes, cpu_rb.bytes,
                    "bytes mismatch for {format:?} im_rd={image_read_bit:#x} clr_on_cvg={color_on_cvg_bit:#x}"
                );
                assert_eq!(
                    gpu_rb.coverage.cells(),
                    cpu_rb.coverage.cells(),
                    "coverage mismatch for {format:?} im_rd={image_read_bit:#x} clr_on_cvg={color_on_cvg_bit:#x}"
                );
            }
        }
    }

    // Loud GPU refusals:
    let key = test_key(16, 16, ColorTargetFormat::Rgba16);
    let mut gpu_surf = gpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let small_draw = TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        [0.0, 0.0],
        [4.0, 4.0],
    )
    .unwrap();

    // 1. TextureFilter::Average refused upfront
    let avg_op = RdpTexRectOp::try_new(
        OtherMode::from_wire((3u32 << 12) | (3u32 << 4), 2 << 8),
        small_draw,
        crate::targets::TexrectTileBindings::single(tile),
        tmem.clone(),
        TextureLutMode::Disabled,
        TexrectShading::new(
            combine_tex0_x_prim_one_cycle(),
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0xffff_ffff),
        ),
        TexrectBlendRegisters::default(),
        Some(full_scissor(16, 16)),
    )
    .unwrap();
    assert!(matches!(
        gpu.submit_batch(
            &mut gpu_surf,
            RdpBatchDepthAttachment::None,
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(avg_op)]).unwrap(),
        ),
        Err(RdpRasterError::GpuUnsupported(_))
    ));

    // 2. Non-passthrough blender with image_read ON + aa_en ON (`non_exact_blend_enabled = true`) refused upfront!
    // With image_read OFF every covered pixel wraps, so blending follows FORCE_BL alone
    // and this mode would be an exact pass-through.
    // Cycle 0 blender: P=COMBINED(0), A=COMBINED(0), M=FOG(2), B=1-A(0) -> dual-source blend when enabled.
    let aa_blend_low = (1u32 << 3) | (1u32 << 6) | (2u32 << 8) | (2u32 << 22);
    let aa_blend_op = RdpTexRectOp::try_new(
        OtherMode::from_wire(3u32 << 4, aa_blend_low),
        small_draw,
        crate::targets::TexrectTileBindings::single(tile),
        tmem.clone(),
        TextureLutMode::Disabled,
        TexrectShading::new(
            combine_tex0_x_prim_one_cycle(),
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0xffff_ffff),
        ),
        TexrectBlendRegisters::default(),
        Some(full_scissor(16, 16)),
    )
    .unwrap();
    assert!(matches!(
        gpu.submit_batch(
            &mut gpu_surf,
            RdpBatchDepthAttachment::None,
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(aa_blend_op)]).unwrap(),
        ),
        Err(RdpRasterError::GpuUnsupported(_))
    ));

    // 3. Unsupported direct tile format (IA16 without TLUT) refused upfront at submit_batch!
    let ia16_tile = TexrectTileBinding::try_from_neutral(
        NeutralTileDescriptor {
            format: NeutralImageFormat::IntensityAlpha,
            size: NeutralPixelSize::Bits16,
            line_words: 2,
            tmem_word_address: 0,
            palette: 0,
            t_mode: NeutralTileAddressMode {
                mirror: false,
                clamp: false,
            },
            mask_t: 0,
            shift_t: 0,
            s_mode: NeutralTileAddressMode {
                mirror: false,
                clamp: false,
            },
            mask_s: 0,
            shift_s: 0,
        },
        NeutralTileSize {
            low_s: 0,
            low_t: 0,
            high_s: 7 * 4,
            high_t: 7 * 4,
        },
    )
    .unwrap();
    let ia16_op = RdpTexRectOp::try_new(
        one_cycle_point_other_mode(),
        small_draw,
        crate::targets::TexrectTileBindings::single(ia16_tile),
        tmem.clone(),
        TextureLutMode::Disabled,
        TexrectShading::new(
            combine_tex0_x_prim_one_cycle(),
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0xffff_ffff),
        ),
        TexrectBlendRegisters::default(),
        Some(full_scissor(16, 16)),
    )
    .unwrap();
    assert!(matches!(
        gpu.submit_batch(
            &mut gpu_surf,
            RdpBatchDepthAttachment::None,
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(ia16_op)]).unwrap(),
        ),
        Err(RdpRasterError::GpuUnsupported(_))
    ));

    // 4. A shader trap survives a clean fill but does not taint a second surface.
    let mut trap_z = gpu
        .create_z_buffer(test_z_key(0x40000, 16, 16), DepthSeed::MaxDepth)
        .unwrap();
    let clean_fill = RdpFillRectOp::try_new(
        key,
        fill_other_mode(),
        FillColor::from_wire(0xffff_ffff),
        crate::FillRectangle::from_wire_fields(0, 0, 15 * 4, 15 * 4),
        full_scissor(16, 16),
    )
    .unwrap()
    .unwrap();
    let mut clean_surf = gpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let _bad_f1 = gpu
        .submit_batch(
            &mut gpu_surf,
            RdpBatchDepthAttachment::Bound(&mut trap_z),
            &interpenetrating_trap_batch(key),
        )
        .unwrap();
    let bad_f2 = gpu
        .submit_batch(
            &mut gpu_surf,
            RdpBatchDepthAttachment::None,
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(clean_fill)]).unwrap(),
        )
        .unwrap()
        .color_fence();
    let clean_f = gpu
        .submit_batch(
            &mut clean_surf,
            RdpBatchDepthAttachment::None,
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(clean_fill)]).unwrap(),
        )
        .unwrap()
        .color_fence();
    // Surface 1 still fails loudly despite the clean batch 2!
    assert!(matches!(
        gpu.readback_surface(&gpu_surf, bad_f2),
        Err(RdpRasterError::GpuShaderTrap { .. })
    ));
    // Surface 2 is completely unaffected!
    assert!(gpu.readback_surface(&clean_surf, clean_f).is_ok());
    gpu.release_surface(gpu_surf).unwrap();
    gpu.release_surface(clean_surf).unwrap();
    gpu.release_z_buffer(trap_z).unwrap();
}

#[cfg(feature = "host-gpu-tests")]
fn interpenetrating_trap_batch(key: ColorTargetKey) -> RdpDrawBatch {
    let combine_shade = CombineParams::from_wire(
        (15u32 << 5) | 31u32,
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32,
    );
    // Interpenetrating + IM_RD=1 on full existing coverage (8) + incoming coverage (8) => wraps -> sticky trap!
    let tri_inter_wrap = make_test_raw_triangle(
        0x0d,
        true,
        4,
        10,
        16,
        4,
        20,
        20,
        0,
        0,
        0,
        Some([255 << 16, 0, 0, 255 << 16]),
        None,
        Some([0x1000_0000, 0, 0, 0]),
    );
    let inter_im_rd_mode = OtherMode::from_wire(
        3u32 << 4,
        0x0010 | 0x0020 | (1u32 << 6) | (1u32 << 10) | (2u32 << 8),
    );
    let op_inter_wrap = RdpRawTriangleOp::try_new(
        key,
        inter_im_rd_mode,
        tri_inter_wrap,
        TexrectShading::new(
            combine_shade,
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0),
        ),
        TexrectBlendRegisters::default(),
        None,
        None,
        full_scissor(key.extent().width(), key.extent().height()),
    )
    .unwrap()
    .unwrap();
    RdpDrawBatch::try_new(key, vec![RdpDrawCommand::RawTriangle(op_inter_wrap)]).unwrap()
}

#[cfg(feature = "host-gpu-tests")]
fn make_test_raw_triangle(
    opcode: u8,
    left_major: bool,
    yh_px: i16,
    ym_px: i16,
    yl_px: i16,
    xh_px: i32,
    xm_px: i32,
    xl_px: i32,
    dxhdy: i32,
    dxmdy: i32,
    dxldy: i32,
    shade_rgba_q16: Option<[i32; 4]>,
    tex_stw_q16: Option<([i32; 3], [i32; 3], [i32; 3])>, // (base, dx, de)
    depth_q16: Option<[i32; 4]>,                        // [z, dzdx, dzde, dzdy]
) -> RawTriangle {
    let mut words: Vec<u32> = Vec::new();
    let yh = (yh_px * 4) as u16;
    let ym = (ym_px * 4) as u16;
    let yl = (yl_px * 4) as u16;
    words.push((u32::from(left_major) << 23) | u32::from(yl));
    words.push((u32::from(ym) << 16) | u32::from(yh));
    words.push((xl_px << 16) as u32);
    words.push(dxldy as u32);
    words.push((xh_px << 16) as u32);
    words.push(dxhdy as u32);
    words.push((xm_px << 16) as u32);
    words.push(dxmdy as u32);

    let push_coeff_block = |words: &mut Vec<u32>, base: [i32; 4], dx: [i32; 4], de: [i32; 4], dy: [i32; 4]| {
        let pack_hi = |a: i32, b: i32| (((a >> 16) as u16 as u32) << 16) | ((b >> 16) as u16 as u32);
        let pack_lo = |a: i32, b: i32| ((a as u16 as u32) << 16) | (b as u16 as u32);
        // base int, dx int, base frac, dx frac
        words.push(pack_hi(base[0], base[1]));
        words.push(pack_hi(base[2], base[3]));
        words.push(pack_hi(dx[0], dx[1]));
        words.push(pack_hi(dx[2], dx[3]));
        words.push(pack_lo(base[0], base[1]));
        words.push(pack_lo(base[2], base[3]));
        words.push(pack_lo(dx[0], dx[1]));
        words.push(pack_lo(dx[2], dx[3]));
        // de int, dy int, de frac, dy frac
        words.push(pack_hi(de[0], de[1]));
        words.push(pack_hi(de[2], de[3]));
        words.push(pack_hi(dy[0], dy[1]));
        words.push(pack_hi(dy[2], dy[3]));
        words.push(pack_lo(de[0], de[1]));
        words.push(pack_lo(de[2], de[3]));
        words.push(pack_lo(dy[0], dy[1]));
        words.push(pack_lo(dy[2], dy[3]));
    };

    if let Some(rgba) = shade_rgba_q16 {
        push_coeff_block(
            &mut words,
            rgba,
            [0x0002_0000, -0x0001_0000, 0x0001_0000, 0],
            [0x0001_0000, 0x0002_0000, -0x0001_0000, 0],
            [0x0001_0000, 0x0002_0000, -0x0001_0000, 0],
        );
    }
    if let Some((base, dx, de)) = tex_stw_q16 {
        push_coeff_block(
            &mut words,
            [base[0], base[1], base[2], 0],
            [dx[0], dx[1], dx[2], 0],
            [de[0], de[1], de[2], 0],
            [de[0], de[1], de[2], 0],
        );
    }
    if let Some([z, dzdx, dzde, dzdy]) = depth_q16 {
        words.push(z as u32);
        words.push(dzdx as u32);
        words.push(dzde as u32);
        words.push(dzdy as u32);
    }
    RawTriangle::decode_u32_words(opcode, &words).expect("test raw triangle decodes")
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn gpu_rdp_raster_backend_matches_cpu_raw_triangle_shaded_textured_and_depth_bit_exact() {
    use super::gpu::GpuRdpRasterBackend;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let (tmem, tile) = make_rgba16_tmem_snapshot(8, 8, 5);

    // Combine: OneCycle SHADE (4) for flat/shaded untextured:
    //   Color: (SHADE - ZERO) * ONE + ZERO -> A=4, B=15, C=6? Actually (0 - 0)*0 + SHADE => A=15, B=15, C=31, D=4
    //   Alpha: (0 - 0)*0 + SHADE => A=7, B=7, C=7, D=4
    let combine_shade = CombineParams::from_wire(
        (15u32 << 5) | 31u32,
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32,
    );
    // Combine: OneCycle TEXEL0 * SHADE:
    //   Color: (TEXEL0(1) - ZERO(15)) * SHADE(4) + ZERO(7)
    //   Alpha: (TEXEL0(1) - ZERO(7)) * SHADE(4) + ZERO(7)
    let combine_tex0_x_shade = CombineParams::from_wire(
        (1u32 << 5) | 4u32,
        (15u32 << 24) | (1u32 << 21) | (4u32 << 18) | (7u32 << 12) | (7u32 << 6) | 7u32,
    );

    for format in [ColorTargetFormat::Rgba16, ColorTargetFormat::Rgba32] {
        let key = test_key(32, 24, format);
        let z_key = test_z_key(0x40000, 32, 24);
        let mut cpu_surf = cpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut cpu_z = cpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();
        let mut gpu_surf = gpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut gpu_z = gpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();

        // 1. Background FillRectangle
        let bg_fill = RdpFillRectOp::try_new(
            key,
            fill_other_mode(),
            FillColor::from_wire(0x0001_0001),
            crate::FillRectangle::from_wire_fields(0, 0, 31 * 4, 23 * 4),
            full_scissor(32, 24),
        )
        .unwrap()
        .unwrap();

        // 2. Shaded + Z-buffered (Z_CMP + Z_UPD, Opaque, Pixel Z) far triangle at Z = 0x2000_0000
        let tri_far = make_test_raw_triangle(
            0x0d, // shade + zbuffer
            true,
            2,
            12,
            20,
            4,
            24,
            24,
            0x0000_4000,
            0x0000_0000,
            -0x0000_8000,
            Some([180 << 16, 40 << 16, 40 << 16, 255 << 16]),
            None,
            Some([0x2000_0000, 0x0001_0000, 0x0000_8000, 0x0000_8000]),
        );
        // OneCycle, AlphaDither=Disabled(3<<4), Z_CMP(0x10), Z_UPD(0x20), ZMODE_OPA(0), CVG_DST_FULL(2<<8)
        let z_opa_mode = OtherMode::from_wire(3u32 << 4, 0x0010 | 0x0020 | (2u32 << 8));
        let op_far = RdpRawTriangleOp::try_new(
            key,
            z_opa_mode,
            tri_far,
            TexrectShading::new(combine_shade, Color4::from_wire(0), PrimColor::from_wire(0, 0)),
            TexrectBlendRegisters::default(),
            None,
            None,
            full_scissor(32, 24),
        )
        .unwrap()
        .unwrap();

        // 3. Textured + Shaded + Z-buffered (nearer Z = 0x1000_0000, perspective) overlapping tri_far
        let tri_near = make_test_raw_triangle(
            0x0f, // shade + texture + zbuffer
            true,
            4,
            12,
            18,
            6,
            26,
            26,
            0x0000_2000,
            0x0000_0000,
            -0x0000_6000,
            Some([220 << 16, 200 << 16, 180 << 16, 255 << 16]),
            Some((
                [0, 0, 0x4000_0000],
                [0x0100_0000, 0, 0],
                [0, 0x0100_0000, 0],
            )),
            Some([0x1000_0000, 0x0000_8000, 0x0000_4000, 0x0000_4000]),
        );
        // OneCycle, TEXTURE_PERSP(1<<19), Bilerp(2<<12), AlphaDither=Disabled(3<<4), Z_CMP|Z_UPD|CVG_DST_FULL
        let z_tex_mode = OtherMode::from_wire(
            (1u32 << 19) | (2u32 << 12) | (3u32 << 4),
            0x0010 | 0x0020 | (2u32 << 8),
        );
        let tri_tex = RdpTriangleTexture::new(tile, tmem.clone(), z_tex_mode);
        let op_near = RdpRawTriangleOp::try_new(
            key,
            z_tex_mode,
            tri_near,
            TexrectShading::new(
                combine_tex0_x_shade,
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0),
            ),
            TexrectBlendRegisters::default(),
            Some(tri_tex),
            None,
            full_scissor(32, 24),
        )
        .unwrap()
        .unwrap();

        // 4. Behind triangle with G_ZS_PRIM (Z=0x7000 -> 0x38000, behind both) — must be Z-rejected where overlapped!
        let tri_behind = make_test_raw_triangle(
            0x0c, // shade only (uses G_ZS_PRIM!)
            true,
            6,
            14,
            22,
            2,
            28,
            28,
            0x0000_1000,
            0x0000_0000,
            -0x0000_2000,
            Some([40 << 16, 240 << 16, 40 << 16, 255 << 16]),
            None,
            None,
        );
        // Z_CMP(0x10), Z_UPD(0x20), Z_SRC_PRIM(1<<2), ZMODE_XLU(2<<10), CVG_DST_FULL(2<<8)
        let z_prim_mode =
            OtherMode::from_wire(3u32 << 4, 0x0004 | 0x0010 | 0x0020 | (2u32 << 10) | (2u32 << 8));
        let op_behind = RdpRawTriangleOp::try_new(
            key,
            z_prim_mode,
            tri_behind,
            TexrectShading::new(combine_shade, Color4::from_wire(0), PrimColor::from_wire(0, 0)),
            TexrectBlendRegisters::default(),
            None,
            Some(PrimDepth::from_wire(0x7000 << 16)),
            full_scissor(32, 24),
        )
        .unwrap()
        .unwrap();

        let batch = RdpDrawBatch::try_new(
            key,
            vec![
                RdpDrawCommand::FillRect(bg_fill),
                RdpDrawCommand::RawTriangle(op_far),
                RdpDrawCommand::RawTriangle(op_near),
                RdpDrawCommand::RawTriangle(op_behind),
            ],
        )
        .unwrap();

        let waits_before = gpu.sync_wait_total();
        let cpu_f = cpu
            .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::Bound(&mut cpu_z), &batch)
            .unwrap();
        let gpu_f = gpu
            .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::Bound(&mut gpu_z), &batch)
            .unwrap();
        assert_eq!(gpu.sync_wait_total(), waits_before);

        let cpu_rb = cpu.readback_surface(&cpu_surf, cpu_f.color_fence()).unwrap();
        let gpu_rb = gpu.readback_surface(&gpu_surf, gpu_f.color_fence()).unwrap();
        let cpu_z_rb = cpu
            .readback_z_buffer(&cpu_z, cpu_f.depth_fence().unwrap())
            .unwrap();
        let gpu_z_rb = gpu
            .readback_z_buffer(&gpu_z, gpu_f.depth_fence().unwrap())
            .unwrap();
        assert_eq!(gpu_rb.bytes, cpu_rb.bytes, "RawTriangle bytes diverged for {format:?}");
        assert_eq!(
            gpu_rb.coverage.cells(),
            cpu_rb.coverage.cells(),
            "RawTriangle coverage diverged for {format:?}"
        );
        assert_eq!(gpu_z_rb.cells, cpu_z_rb.cells, "RawTriangle depth diverged for {format:?}");
    }

    // Production `WgpuBackend` lazy GPU-resident session + lazy readback integration test:
    let (mut backend, _session) = crate::production::WgpuBackend::try_new().unwrap();
    backend
        .create_inner(&fn64_render::RenderConfig::ntsc(32, 24))
        .expect("host GPU create_inner succeeds");
    // Session is lazily initialized on first submit (no shader compile cost on create_inner).
    assert_eq!(backend.gpu_rdp_sync_wait_total(), None);

    let key = test_key(32, 24, ColorTargetFormat::Rgba16);
    let z_key = test_z_key(0x40000, 32, 24);
    let bg_fill = RdpFillRectOp::try_new(
        key,
        fill_other_mode(),
        FillColor::from_wire(0x0001_0001),
        crate::FillRectangle::from_wire_fields(0, 0, 31 * 4, 23 * 4),
        full_scissor(32, 24),
    )
    .unwrap()
    .unwrap();
    let tri = make_test_raw_triangle(
        0x0d,
        true,
        2,
        12,
        20,
        4,
        24,
        24,
        0x0000_4000,
        0x0000_0000,
        -0x0000_8000,
        Some([180 << 16, 40 << 16, 40 << 16, 255 << 16]),
        None,
        Some([0x2000_0000, 0x0001_0000, 0x0000_8000, 0x0000_8000]),
    );
    let z_opa_mode = OtherMode::from_wire(3u32 << 4, 0x0010 | 0x0020 | (2u32 << 8));
    let tri_op = RdpRawTriangleOp::try_new(
        key,
        z_opa_mode,
        tri,
        TexrectShading::new(combine_shade, Color4::from_wire(0), PrimColor::from_wire(0, 0)),
        TexrectBlendRegisters::default(),
        None,
        None,
        full_scissor(32, 24),
    )
    .unwrap()
    .unwrap();
    let batch1 = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(bg_fill)]).unwrap();
    let batch2 = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::RawTriangle(tri_op)]).unwrap();

    // Back-to-back batches stay GPU-resident with 0 synchronous polls.
    let _f1 = backend
        .submit_gpu_rdp_batch(
            SurfaceSeed::ZeroedFullCoverage,
            DepthAttachmentSeed::None,
            &batch1,
        )
        .unwrap();
    let f2 = backend
        .submit_gpu_rdp_batch(
            SurfaceSeed::ZeroedFullCoverage,
            DepthAttachmentSeed::Bound {
                key: z_key,
                seed_if_missing: DepthSeed::MaxDepth,
            },
            &batch2,
        )
        .unwrap();
    assert_eq!(backend.gpu_rdp_sync_wait_total(), Some(0));
    assert_eq!(
        backend.gpu_rdp_host_sync_state(key),
        Some(super::session::GpuHostSyncState::DirtyOnGpu(f2.color_fence()))
    );
    assert_eq!(
        backend.gpu_rdp_z_host_sync_state(z_key),
        Some(super::session::GpuZHostSyncState::DirtyOnGpu(
            f2.depth_fence().unwrap()
        ))
    );
    assert!(backend.gpu_rdp_surface_buffer(key).unwrap().is_some());
    assert!(backend.gpu_rdp_z_buffer(z_key).unwrap().is_some());

    // Lazy materialization runs 1 color readback + 1 depth readback, matches CPU oracle bit-for-bit, and marks Clean.
    let mut cpu_surf = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut cpu_z = cpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();
    let _ = cpu
        .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::None, &batch1)
        .unwrap();
    let cpu_f2 = cpu
        .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::Bound(&mut cpu_z), &batch2)
        .unwrap();
    let cpu_rb = cpu.readback_surface(&cpu_surf, cpu_f2.color_fence()).unwrap();
    let cpu_z_rb = cpu
        .readback_z_buffer(&cpu_z, cpu_f2.depth_fence().unwrap())
        .unwrap();

    let prod_rb = backend
        .materialize_gpu_rdp_surface_lazy(key)
        .unwrap()
        .expect("dirty GPU surface materializes on demand");
    let prod_z_rb = backend
        .materialize_gpu_rdp_z_lazy(z_key)
        .unwrap()
        .expect("dirty GPU z-buffer materializes on demand");
    assert_eq!(backend.gpu_rdp_sync_wait_total(), Some(2));
    assert_eq!(
        backend.gpu_rdp_host_sync_state(key),
        Some(super::session::GpuHostSyncState::Clean)
    );
    assert_eq!(
        backend.gpu_rdp_z_host_sync_state(z_key),
        Some(super::session::GpuZHostSyncState::Clean)
    );
    // Repeat lazy materialize is a 0-poll no-op.
    assert!(backend.materialize_gpu_rdp_surface_lazy(key).unwrap().is_none());
    assert!(backend.materialize_gpu_rdp_z_lazy(z_key).unwrap().is_none());
    assert_eq!(backend.gpu_rdp_sync_wait_total(), Some(2));
    assert_eq!(prod_rb.bytes, cpu_rb.bytes);
    assert_eq!(prod_rb.coverage.cells(), cpu_rb.coverage.cells());
    assert_eq!(prod_z_rb.cells, cpu_z_rb.cells);

    // Invalidating the surface evicts it cleanly.
    assert!(backend.invalidate_gpu_rdp_surface(key));
    assert_eq!(backend.gpu_rdp_host_sync_state(key), None);
    assert!(backend.gpu_rdp_surface_buffer(key).unwrap().is_none());
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn gpu_rdp_raster_backend_matches_cpu_raw_triangle_affine_depth_modes_coverage_and_session_errors() {
    use super::gpu::GpuRdpRasterBackend;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let (tmem, tile) = make_rgba16_tmem_snapshot(8, 8, 9);

    let combine_shade = CombineParams::from_wire(
        (15u32 << 5) | 31u32,
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32,
    );
    let combine_tex0_x_shade = CombineParams::from_wire(
        (1u32 << 5) | 4u32,
        (15u32 << 24) | (1u32 << 21) | (4u32 << 18) | (7u32 << 12) | (7u32 << 6) | 7u32,
    );

    let key = test_key(32, 24, ColorTargetFormat::Rgba16);

    // 1. Boundary guard (m6): supplying RdpTriangleTexture on an untextured RawTriangle fails loudly.
    let untextured_tri = make_test_raw_triangle(
        0x0c,
        true,
        2,
        10,
        18,
        4,
        20,
        20,
        0x0000_4000,
        0,
        -0x0000_4000,
        Some([200 << 16, 100 << 16, 50 << 16, 255 << 16]),
        None,
        None,
    );
    let affine_mode = OtherMode::from_wire(3u32 << 4, 2u32 << 8); // TEXTURE_PERSP = 0
    assert!(matches!(
        RdpRawTriangleOp::try_new(
            key,
            affine_mode,
            untextured_tri,
            TexrectShading::new(combine_shade, Color4::from_wire(0), PrimColor::from_wire(0, 0)),
            TexrectBlendRegisters::default(),
            Some(RdpTriangleTexture::new(tile, tmem.clone(), affine_mode)),
            None,
            full_scissor(32, 24),
        ),
        Err(RdpRasterError::UnexpectedTextureOnUntexturedTriangle)
    ));

    // 2. Affine (G_TP_NONE) textured triangle + TwoCycle + Z_UPD-only + Z_CMP-only + Decal +
    //    Interpenetrating (non-wrapping) + partial edge coverage with Clamp/Wrap/Save & im_rd ON/OFF.
    let z_key = test_z_key(0x40000, 32, 24);
    let mut cpu_surf = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut cpu_z = cpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();
    let mut gpu_surf = gpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut gpu_z = gpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();

    // 2a. Affine textured triangle (G_TP_NONE: step s/t by 1 texel = 32 * 65536 = 0x0020_0000 per px)
    let tri_affine = make_test_raw_triangle(
        0x0f,
        true,
        2,
        10,
        18,
        2,
        16,
        16,
        0x0000_4000,
        0,
        -0x0000_4000,
        Some([255 << 16, 255 << 16, 255 << 16, 255 << 16]),
        Some(([0, 0, 0], [0x0020_0000, 0, 0], [0, 0x0020_0000, 0])),
        Some([0x1800_0000, 0x0000_4000, 0x0000_4000, 0x0000_4000]),
    );
    // Z_UPD only (no Z_CMP), affine (TEXTURE_PERSP=0), point-sampled
    let z_upd_only_affine = OtherMode::from_wire(3u32 << 4, 0x0020 | (2u32 << 8));
    let op_affine = RdpRawTriangleOp::try_new(
        key,
        z_upd_only_affine,
        tri_affine,
        TexrectShading::new(
            combine_tex0_x_shade,
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0),
        ),
        TexrectBlendRegisters::default(),
        Some(RdpTriangleTexture::new(tile, tmem.clone(), z_upd_only_affine)),
        None,
        full_scissor(32, 24),
    )
    .unwrap()
    .unwrap();

    // 2b. Z_CMP-only + DepthMode::Decal (3 << 10) + TwoCycle
    let tri_decal = make_test_raw_triangle(
        0x0f,
        true,
        4,
        12,
        20,
        4,
        18,
        18,
        0x0000_4000,
        0,
        -0x0000_4000,
        Some([180 << 16, 220 << 16, 120 << 16, 255 << 16]),
        Some(([0, 0, 0], [0x0020_0000, 0, 0], [0, 0x0020_0000, 0])),
        Some([0x1800_0000, 0x0000_4000, 0x0000_4000, 0x0000_4000]),
    );
    let decal_two_cycle = OtherMode::from_wire(
        (1u32 << 20) | (3u32 << 4),
        0x0010 | (3u32 << 10) | (2u32 << 8),
    );
    let op_decal = RdpRawTriangleOp::try_new(
        key,
        decal_two_cycle,
        tri_decal,
        TexrectShading::new(
            combine_two_cycle_tex0_prim_env(),
            Color4::from_wire(0x80a0_c0ff),
            PrimColor::from_wire(0, 0xe0c0_a0ff),
        ),
        TexrectBlendRegisters::default(),
        Some(RdpTriangleTexture::new(tile, tmem.clone(), decal_two_cycle)),
        None,
        full_scissor(32, 24),
    )
    .unwrap()
    .unwrap();

    // 2c. DepthMode::Interpenetrating (1 << 10) with image_read OFF (no wrap -> passes cleanly)
    let tri_inter = make_test_raw_triangle(
        0x0d,
        true,
        6,
        14,
        22,
        10,
        28,
        28,
        0x0000_6000,
        0,
        -0x0000_6000,
        Some([90 << 16, 140 << 16, 240 << 16, 200 << 16]),
        None,
        Some([0x1600_0000, 0x0000_2000, 0x0000_2000, 0x0000_2000]),
    );
    let inter_mode = OtherMode::from_wire(3u32 << 4, 0x0010 | 0x0020 | (1u32 << 10) | (2u32 << 8));
    let op_inter = RdpRawTriangleOp::try_new(
        key,
        inter_mode,
        tri_inter,
        TexrectShading::new(combine_shade, Color4::from_wire(0), PrimColor::from_wire(0, 0)),
        TexrectBlendRegisters::default(),
        None,
        None,
        full_scissor(32, 24),
    )
    .unwrap()
    .unwrap();

    // 2d. Sloped-edge partial coverage across Clamp(0), Wrap(1), Save(3) with
    //     cvg_x_alpha(1<<12), alpha_cvg_sel(1<<13), and image_read ON(1<<6) / OFF(0).
    let mut cmds = vec![
        RdpDrawCommand::RawTriangle(op_affine),
        RdpDrawCommand::RawTriangle(op_decal),
        RdpDrawCommand::RawTriangle(op_inter),
    ];
    for (idx, (cvg_dst_bits, im_rd_bit)) in [
        (0u32, 0u32),
        (0u32, 1u32 << 6),
        (1u32, 1u32 << 6),
        (3u32, 1u32 << 6),
    ]
    .into_iter()
    .enumerate()
    {
        let x_off = (idx as i32) * 4;
        let sloped = make_test_raw_triangle(
            0x0c,
            true,
            2,
            10,
            18,
            4 + x_off,
            14 + x_off,
            14 + x_off,
            0x0000_5555,
            0x0000_2222,
            -0x0000_7777,
            Some([200 << 16, 120 << 16, 80 << 16, 160 << 16]),
            None,
            None,
        );
        let low = im_rd_bit | (cvg_dst_bits << 8) | (1u32 << 12) | (1u32 << 13);
        let op = RdpRawTriangleOp::try_new(
            key,
            OtherMode::from_wire(3u32 << 4, low),
            sloped,
            TexrectShading::new(combine_shade, Color4::from_wire(0), PrimColor::from_wire(0, 0)),
            TexrectBlendRegisters::default(),
            None,
            None,
            full_scissor(32, 24),
        )
        .unwrap()
        .unwrap();
        cmds.push(RdpDrawCommand::RawTriangle(op));
    }

    let batch = RdpDrawBatch::try_new(key, cmds).unwrap();
    let cpu_f = cpu
        .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::Bound(&mut cpu_z), &batch)
        .unwrap();
    let gpu_f = gpu
        .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::Bound(&mut gpu_z), &batch)
        .unwrap();
    let cpu_rb = cpu.readback_surface(&cpu_surf, cpu_f.color_fence()).unwrap();
    let gpu_rb = gpu.readback_surface(&gpu_surf, gpu_f.color_fence()).unwrap();
    let cpu_z_rb = cpu
        .readback_z_buffer(&cpu_z, cpu_f.depth_fence().unwrap())
        .unwrap();
    let gpu_z_rb = gpu
        .readback_z_buffer(&gpu_z, gpu_f.depth_fence().unwrap())
        .unwrap();
    assert_eq!(gpu_rb.bytes, cpu_rb.bytes, "affine/depth/coverage bytes diverged");
    assert_eq!(
        gpu_rb.coverage.cells(),
        cpu_rb.coverage.cells(),
        "affine/depth/coverage cells diverged"
    );
    assert_eq!(gpu_z_rb.cells, cpu_z_rb.cells, "affine/depth/coverage depth diverged");

    // 3. Loud GPU trap when DepthMode::Interpenetrating + IM_RD=1 wraps coverage (> 8),
    //    plus `GpuRdpRasterSession` error-state preservation:
    //    - Failed `submit_batch` does NOT create/corrupt surface sync state.
    //    - Failed `materialize_lazy` (sticky GPU trap) keeps `DirtyOnGpu`.
    let (mut backend, _session) = crate::production::WgpuBackend::try_new().unwrap();
    backend
        .create_inner(&fn64_render::RenderConfig::ntsc(32, 24))
        .expect("host GPU create_inner succeeds");

    // Failed submit on a fresh key (TextureFilter::Average is rejected upfront) must not leave a surface.
    let small_draw = TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        },
        [0.0, 0.0],
        [4.0, 4.0],
    )
    .unwrap();
    let avg_op = RdpTexRectOp::try_new(
        OtherMode::from_wire((3u32 << 12) | (3u32 << 4), 2 << 8),
        small_draw,
        crate::targets::TexrectTileBindings::single(tile),
        tmem.clone(),
        TextureLutMode::Disabled,
        TexrectShading::new(
            combine_tex0_x_prim_one_cycle(),
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0xffff_ffff),
        ),
        TexrectBlendRegisters::default(),
        Some(full_scissor(32, 24)),
    )
    .unwrap();
    let bad_submit_batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(avg_op)]).unwrap();
    assert!(matches!(
        backend.submit_gpu_rdp_batch(
            SurfaceSeed::ZeroedFullCoverage,
            DepthAttachmentSeed::None,
            &bad_submit_batch,
        ),
        Err(RdpRasterError::GpuUnsupported(_))
    ));
    assert_eq!(backend.gpu_rdp_host_sync_state(key), None);

    let trap_batch = interpenetrating_trap_batch(key);
    let trap_fences = backend
        .submit_gpu_rdp_batch(
            SurfaceSeed::ZeroedFullCoverage,
            DepthAttachmentSeed::Bound {
                key: z_key,
                seed_if_missing: DepthSeed::MaxDepth,
            },
            &trap_batch,
        )
        .unwrap();
    assert!(matches!(
        backend.materialize_gpu_rdp_surface_lazy(key),
        Err(RdpRasterError::GpuShaderTrap { .. })
    ));
    // Failed readback must keep the surface `DirtyOnGpu(trap_fence)` rather than marking `Clean`.
    assert_eq!(
        backend.gpu_rdp_host_sync_state(key),
        Some(super::session::GpuHostSyncState::DirtyOnGpu(
            trap_fences.color_fence()
        ))
    );
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn gpu_rdp_raster_shared_z_buffer_across_multiple_color_targets_bit_exact() {
    let (mut backend, _session) = crate::production::WgpuBackend::try_new().unwrap();
    backend
        .create_inner(&fn64_render::RenderConfig::ntsc(32, 24))
        .expect("host GPU create_inner succeeds");

    let cfb0 = test_key_at(0x10000, 32, 24, ColorTargetFormat::Rgba16);
    let cfb1 = test_key_at(0x20000, 32, 24, ColorTargetFormat::Rgba16);
    let shared_z = test_z_key(0x40000, 32, 24);

    let combine_shade = CombineParams::from_wire(
        (15u32 << 5) | 31u32,
        (15u32 << 24) | (7u32 << 21) | (7u32 << 18) | (7u32 << 12) | (4u32 << 6) | 4u32,
    );
    let z_mode = OtherMode::from_wire(3u32 << 4, 0x0010 | 0x0020 | (2u32 << 8));

    // Near occluder into CFB0 writes depth Z=0x1000_0000 into shared_z.
    let tri_near = make_test_raw_triangle(
        0x0d,
        true,
        4,
        12,
        20,
        4,
        20,
        20,
        0,
        0,
        0,
        Some([255 << 16, 40 << 16, 40 << 16, 255 << 16]),
        None,
        Some([0x1000_0000, 0, 0, 0]),
    );
    let op_cfb0 = RdpRawTriangleOp::try_new(
        cfb0,
        z_mode,
        tri_near,
        TexrectShading::new(combine_shade, Color4::from_wire(0), PrimColor::from_wire(0, 0)),
        TexrectBlendRegisters::default(),
        None,
        None,
        full_scissor(32, 24),
    )
    .unwrap()
    .unwrap();

    // Farther triangle into CFB1 (Z=0x2000_0000) sharing `shared_z` must be occluded where CFB0 wrote!
    let tri_far = make_test_raw_triangle(
        0x0d,
        true,
        2,
        12,
        22,
        2,
        28,
        28,
        0,
        0,
        0,
        Some([40 << 16, 255 << 16, 40 << 16, 255 << 16]),
        None,
        Some([0x2000_0000, 0, 0, 0]),
    );
    let op_cfb1 = RdpRawTriangleOp::try_new(
        cfb1,
        z_mode,
        tri_far,
        TexrectShading::new(combine_shade, Color4::from_wire(0), PrimColor::from_wire(0, 0)),
        TexrectBlendRegisters::default(),
        None,
        None,
        full_scissor(32, 24),
    )
    .unwrap()
    .unwrap();

    let batch0 = RdpDrawBatch::try_new(cfb0, vec![RdpDrawCommand::RawTriangle(op_cfb0)]).unwrap();
    let batch1 = RdpDrawBatch::try_new(cfb1, vec![RdpDrawCommand::RawTriangle(op_cfb1)]).unwrap();

    // Submit both batches with 0 synchronous GPU waits; CFB1 reuses CFB0's GPU-resident shared_z!
    let _f0 = backend
        .submit_gpu_rdp_batch(
            SurfaceSeed::ZeroedFullCoverage,
            DepthAttachmentSeed::Bound {
                key: shared_z,
                seed_if_missing: DepthSeed::MaxDepth,
            },
            &batch0,
        )
        .unwrap();
    let _f1 = backend
        .submit_gpu_rdp_batch(
            SurfaceSeed::ZeroedFullCoverage,
            DepthAttachmentSeed::Bound {
                key: shared_z,
                seed_if_missing: DepthSeed::Zeroed,
            },
            &batch1,
        )
        .unwrap();
    assert_eq!(backend.gpu_rdp_sync_wait_total(), Some(0));

    // Compare against CPU oracle sharing one ZBufferHandle across cfb0 and cfb1.
    let mut cpu = CpuRdpRasterBackend::new();
    let mut cpu_cfb0 = cpu
        .create_surface(cfb0, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut cpu_cfb1 = cpu
        .create_surface(cfb1, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut cpu_z = cpu.create_z_buffer(shared_z, DepthSeed::MaxDepth).unwrap();
    let cf0 = cpu
        .submit_batch(&mut cpu_cfb0, RdpBatchDepthAttachment::Bound(&mut cpu_z), &batch0)
        .unwrap();
    let cf1 = cpu
        .submit_batch(&mut cpu_cfb1, RdpBatchDepthAttachment::Bound(&mut cpu_z), &batch1)
        .unwrap();
    let cpu_rb0 = cpu.readback_surface(&cpu_cfb0, cf0.color_fence()).unwrap();
    let cpu_rb1 = cpu.readback_surface(&cpu_cfb1, cf1.color_fence()).unwrap();
    let cpu_z_rb = cpu
        .readback_z_buffer(&cpu_z, cf1.depth_fence().unwrap())
        .unwrap();

    let gpu_rb0 = backend.materialize_gpu_rdp_surface_lazy(cfb0).unwrap().unwrap();
    let gpu_rb1 = backend.materialize_gpu_rdp_surface_lazy(cfb1).unwrap().unwrap();
    let gpu_z_rb = backend.materialize_gpu_rdp_z_lazy(shared_z).unwrap().unwrap();
    assert_eq!(gpu_rb0.bytes, cpu_rb0.bytes);
    assert_eq!(gpu_rb1.bytes, cpu_rb1.bytes);
    assert_eq!(gpu_z_rb.cells, cpu_z_rb.cells);
    // Non-vacuity: pixel (8, 8) in CFB1 was occluded by CFB0's depth, so it stayed zeroed (0x0001).
    let idx_8_8 = (8 * 32 + 8) * 2;
    assert_eq!(&gpu_rb1.bytes[idx_8_8..idx_8_8 + 2], &[0x00, 0x01]);
    // Meanwhile pixel (24, 10) in CFB1 was outside CFB0's triangle, so it drew green.
    let idx_24_10 = (10 * 32 + 24) * 2;
    assert_ne!(&gpu_rb1.bytes[idx_24_10..idx_24_10 + 2], &[0x00, 0x01]);
}

#[cfg(feature = "host-gpu-tests")]
#[test]
#[ignore = "180-frame before/after Metal benchmark for PM #785 Slice 1"]
fn rdp_tile_raster_180_frame_cpu_vs_gpu_resident_benchmark() {
    use super::gpu::GpuRdpRasterBackend;
    use std::time::Instant;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();

    let key = test_key(320, 240, ColorTargetFormat::Rgba16);
    let z_key = test_z_key(0x40000, 320, 240);
    let mut cpu_surf = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut cpu_z = cpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();
    let mut gpu_surf = gpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut gpu_z = gpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();

    let (tmem, tile) = make_rgba16_tmem_snapshot(16, 16, 7);
    let bg_fill = RdpFillRectOp::try_new(
        key,
        fill_other_mode(),
        FillColor::from_wire(0x0001_0001),
        crate::FillRectangle::from_wire_fields(0, 0, 319 * 4, 239 * 4),
        full_scissor(320, 240),
    )
    .unwrap()
    .unwrap();

    let mut commands = vec![RdpDrawCommand::FillRect(bg_fill)];
    let combine_tex0_x_shade = CombineParams::from_wire(
        (1u32 << 5) | 4u32,
        (15u32 << 24) | (1u32 << 21) | (4u32 << 18) | (7u32 << 12) | (7u32 << 6) | 7u32,
    );
    let z_tex_mode = OtherMode::from_wire(
        (1u32 << 19) | (2u32 << 12) | (3u32 << 4),
        0x0010 | 0x0020 | (2u32 << 8),
    );
    let tri_tex = RdpTriangleTexture::new(tile, tmem.clone(), z_tex_mode);
    // 8 shaded + perspective-textured + Z-buffered triangles (64x64 each)
    for i in 0..8u32 {
        let x0 = ((i % 4) * 76 + 10) as i32;
        let y0 = ((i / 4) * 110 + 10) as i16;
        let tri = make_test_raw_triangle(
            0x0f,
            true,
            y0,
            y0 + 32,
            y0 + 64,
            x0,
            x0 + 64,
            x0 + 64,
            0x0000_2000,
            0,
            -0x0000_4000,
            Some([220 << 16, 200 << 16, 180 << 16, 255 << 16]),
            Some(([0, 0, 0x4000_0000], [0x0080_0000, 0, 0], [0, 0x0080_0000, 0])),
            Some([0x1800_0000 - (i as i32) * 0x0100_0000, 0x0000_4000, 0x0000_2000, 0x0000_2000]),
        );
        let op = RdpRawTriangleOp::try_new(
            key,
            z_tex_mode,
            tri,
            TexrectShading::new(
                combine_tex0_x_shade,
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0),
            ),
            TexrectBlendRegisters::default(),
            Some(tri_tex.clone()),
            None,
            full_scissor(320, 240),
        )
        .unwrap()
        .unwrap();
        commands.push(RdpDrawCommand::RawTriangle(op));
    }
    for i in 0..16u32 {
        let x0 = (i % 4) * 76 + 8;
        let y0 = (i / 4) * 56 + 8;
        let draw = TexrectDraw::try_from_viewport_and_texcoords(
            RectViewportPixels {
                left: x0 as i32,
                top: y0 as i32,
                right: (x0 + 64) as i32,
                bottom: (y0 + 48) as i32,
            },
            [0.0, 0.0],
            [16.0, 16.0],
        )
        .unwrap();
        let op = RdpTexRectOp::try_new(
            one_cycle_point_other_mode(),
            draw,
            crate::targets::TexrectTileBindings::single(tile),
            tmem.clone(),
            TextureLutMode::Disabled,
            TexrectShading::new(
                combine_tex0_x_prim_one_cycle(),
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0xffff_ffff),
            ),
            TexrectBlendRegisters::default(),
            Some(full_scissor(320, 240)),
        )
        .unwrap();
        commands.push(RdpDrawCommand::TexRect(op));
    }
    let batch = RdpDrawBatch::try_new(key, commands).unwrap();

    let percentile = |samples: &mut Vec<f64>, p: f64| -> f64 {
        samples.sort_by(|a, b| a.total_cmp(b));
        let idx = ((samples.len() as f64 - 1.0) * p).round() as usize;
        samples[idx.min(samples.len() - 1)]
    };

    let mut cpu_ms = Vec::with_capacity(180);
    let mut last_cpu_fence = None;
    for i in 0..190 {
        let t0 = Instant::now();
        last_cpu_fence = Some(
            cpu.submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::Bound(&mut cpu_z), &batch)
                .unwrap(),
        );
        if i >= 10 {
            cpu_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }

    let mut gpu_submit_ms = Vec::with_capacity(180);
    let mut last_gpu_fence = None;
    let total_t0 = Instant::now();
    for i in 0..190 {
        let t0 = Instant::now();
        last_gpu_fence = Some(
            gpu.submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::Bound(&mut gpu_z), &batch)
                .unwrap(),
        );
        if i >= 10 {
            gpu_submit_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    assert_eq!(gpu.sync_wait_total(), 0);

    // Final fence-guarded readback measures full GPU completion AND proves bit-exact output.
    let cpu_f = last_cpu_fence.unwrap();
    let gpu_f = last_gpu_fence.unwrap();
    let cpu_rb = cpu.readback_surface(&cpu_surf, cpu_f.color_fence()).unwrap();
    let gpu_rb = gpu.readback_surface(&gpu_surf, gpu_f.color_fence()).unwrap();
    let cpu_z_rb = cpu
        .readback_z_buffer(&cpu_z, cpu_f.depth_fence().unwrap())
        .unwrap();
    let gpu_z_rb = gpu
        .readback_z_buffer(&gpu_z, gpu_f.depth_fence().unwrap())
        .unwrap();
    let total_with_drain_ms = total_t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(gpu_rb.bytes, cpu_rb.bytes);
    assert_eq!(gpu_rb.coverage.cells(), cpu_rb.coverage.cells());
    assert_eq!(gpu_z_rb.cells, cpu_z_rb.cells);

    eprintln!(
        "[bench-180-frames 320x240 FillRect+8xRawTri(Z+Tex+Shade)+16xTexRect] CPU p50={:.3}ms p95={:.3}ms | GPU-resident submit p50={:.3}ms p95={:.3}ms amortized_with_gpu_drain={:.3}ms/frame submit_sync_waits=0",
        percentile(&mut cpu_ms, 0.50),
        percentile(&mut cpu_ms, 0.95),
        percentile(&mut gpu_submit_ms, 0.50),
        percentile(&mut gpu_submit_ms, 0.95),
        total_with_drain_ms / 190.0,
    );
}

#[test]
fn rdp_raw_triangle_op_refuses_cycle1_swapped_texel0_loudly() {
    use super::{RdpRawTriangleOp, RdpTriangleTexture, TmemSnapshot};
    use crate::combiner::CombineParams;
    use crate::raw_dpc::RawTriangle;
    use crate::state::{Color4, PrimColor};
    use crate::targets::fragment::{TexrectBlendRegisters, TexrectShading, TexrectTileBinding};
    use crate::tmem::{TmemGpuProjection, TMEM_VALIDITY_WORDS};
    use fn64_render::{
        NeutralImageFormat, NeutralPixelSize, NeutralTileAddressMode, NeutralTileDescriptor,
        NeutralTileSize,
    };

    let key = test_key(16, 16, ColorTargetFormat::Rgba16);
    let scissor = full_scissor(16, 16);
    // Textured flat triangle (0x0a) covering [2..10) x [2..10).
    let mut words = vec![
        (0x0au32 << 24) | (1 << 23) | (10 * 4),
        ((10 * 4) << 16) | (2 * 4),
        10 << 16,
        0,
        2 << 16,
        0,
        10 << 16,
        0,
    ];
    words.extend([0u32; 16]);
    let mut raw_bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        raw_bytes.extend_from_slice(&w.to_be_bytes());
    }
    let tri = RawTriangle::decode(0x0a, &raw_bytes).unwrap();

    // 2-cycle combiner: cycle 0 = TEXEL0, cycle 1 = wire TEXEL0 (swapped -> tile1).
    let combine = CombineParams::from_wire(
        (15 << 20) | (31 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 31,
        (15 << 28)
            | (15 << 24)
            | (7 << 21)
            | (7 << 18)
            | (1 << 15)
            | (7 << 12)
            | (1 << 9)
            | (1 << 6)
            | (7 << 3)
            | 1,
    );
    let shading = TexrectShading::new(combine, Color4::from_wire(0), PrimColor::from_wire(0, 0));
    let other_mode = OtherMode::from_wire((1u32 << 20) | (3 << 6) | (3 << 4), 0x0f0a_4000);
    let tile = TexrectTileBinding::try_from_neutral(
        NeutralTileDescriptor {
            format: NeutralImageFormat::Rgba,
            size: NeutralPixelSize::Bits16,
            line_words: 1,
            tmem_word_address: 0,
            palette: 0,
            t_mode: NeutralTileAddressMode {
                mirror: false,
                clamp: false,
            },
            mask_t: 0,
            shift_t: 0,
            s_mode: NeutralTileAddressMode {
                mirror: false,
                clamp: false,
            },
            mask_s: 0,
            shift_s: 0,
        },
        NeutralTileSize {
            low_s: 0,
            low_t: 0,
            high_s: 3 * 4,
            high_t: 3 * 4,
        },
    )
    .unwrap();
    let tmem = TmemSnapshot::new(TmemGpuProjection {
        bytes: [0u8; 4096],
        validity_words: [0u32; TMEM_VALIDITY_WORDS],
    });
    let texture = Some(RdpTriangleTexture::new(tile, tmem, other_mode));

    let err = RdpRawTriangleOp::try_new(
        key,
        other_mode,
        tri,
        shading,
        TexrectBlendRegisters::default(),
        texture,
        None,
        scissor,
    )
    .expect_err("RdpRawTriangleOp must refuse cycle-1 swapped TEXEL0 (needs_tile1) loudly");
    assert!(
        matches!(err, RdpRasterError::UnsupportedTriangleTexel1),
        "expected UnsupportedTriangleTexel1, got: {err:?}"
    );
}

/// The GPU tile raster declines a program that reads `K4`/`K5`/`KEY_CENTER`/
/// `KEY_SCALE` (its shader uploads none of those registers), judged on the
/// slices the cycle type evaluates: a `K5` in the first-cycle slice counts
/// in two-cycle mode and not in one-cycle mode, which reads only the second.
#[test]
fn gpu_decline_follows_the_constant_registers_the_evaluated_slices_read() {
    use crate::combiner::{ColorInput, ColorInputSlot, CombineParams};
    use crate::state::{Color4, PrimColor};
    use crate::targets::fragment::TexrectShading;
    // First slice: (PRIMITIVE - ZERO) * K5 + ZERO, alpha all ZERO. Second
    // slice: (COMBINED - COMBINED) * ZERO + COMBINED, alpha (COMBINED -
    // COMBINED) * ZERO + COMBINED.
    let low = (3 << 20) | (15 << 15) | (7 << 12) | (7 << 9) | 16;
    let high = (8 << 28) | (7 << 18) | (7 << 15) | (7 << 12) | (7 << 9);
    let params = CombineParams::from_wire(low, high);
    assert_eq!(params.decode_color(ColorInputSlot::C, false), ColorInput::K5);
    assert_eq!(params.decode_color(ColorInputSlot::C, true), ColorInput::Zero);
    let program = |cycle_bits: u32| {
        let shading = TexrectShading::new(
            params,
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0x8080_80ff),
        )
        .with_constants(crate::CombinerConstantRegisters::default());
        super::CombinerProgram::try_new(OtherMode::from_wire(cycle_bits << 20, 0), shading)
            .unwrap()
    };
    assert!(program(1).reads_constant_registers(), "two-cycle reads slice 0");
    assert!(!program(0).reads_constant_registers(), "one-cycle reads slice 1 only");
}

/// Both batch lanes fold the combiner per draw and have no per-fragment
/// `NOISE` feed, so a program whose evaluated slices read `NOISE` is refused
/// by name and the draw falls back to the per-draw CPU executors. A `NOISE`
/// in the first slice only counts in two-cycle mode.
#[test]
fn batch_lanes_refuse_a_program_whose_evaluated_slices_read_noise() {
    use crate::combiner::{ColorInput, ColorInputSlot, CombineParams};
    use crate::state::{Color4, PrimColor};
    use crate::targets::fragment::TexrectShading;
    // First slice: (NOISE - ZERO) * ZERO + ZERO. Second slice: all ZERO,
    // alpha ONE.
    let low = (7 << 20) | (16 << 15) | (7 << 12) | (7 << 9) | (8 << 5) | 16;
    let high = (8 << 28) | (8 << 24) | (7 << 21) | (7 << 18) | (7 << 15) | (7 << 12) | (7 << 9)
        | (7 << 6)
        | (7 << 3)
        | 6;
    let params = CombineParams::from_wire(low, high);
    assert_eq!(params.decode_color(ColorInputSlot::A, false), ColorInput::Noise);
    assert_ne!(params.decode_color(ColorInputSlot::A, true), ColorInput::Noise);
    let shading = TexrectShading::new(params, Color4::from_wire(0), PrimColor::from_wire(0, 0));
    let other_mode = |cycle_bits: u32| OtherMode::from_wire(cycle_bits << 20, 0);
    assert!(super::CombinerProgram::try_new(other_mode(0), shading).is_ok());
    assert!(super::CombinerProgram::try_new_for_triangle(other_mode(0), shading, false).is_ok());
    assert!(matches!(
        super::CombinerProgram::try_new(other_mode(1), shading),
        Err(RdpRasterError::UnsupportedCombinerNoise)
    ));
    assert!(matches!(
        super::CombinerProgram::try_new_for_triangle(other_mode(1), shading, false),
        Err(RdpRasterError::UnsupportedCombinerNoise)
    ));
}

#[test]
fn hw3b_r2_cvg_x_alpha_zero_alpha_opaque_z_passes_in_cpu_raster() {
    use super::RdpRawTriangleOp;
    use crate::combiner::CombineParams;
    use crate::state::{Color4, PrimColor};
    use crate::targets::fragment::{TexrectBlendRegisters, TexrectShading};

    // Exact B2 scenario: opaque Z_CMP | Z_UPD, IM_RD, !AA_EN, CVG_X_ALPHA,
    // equal Z (frag_z == mem_z), full prim_cov (8) + full mem_cov (8), and
    // combined alpha = 0 -> eff_cov = 0, so eff_cov + mem_cov = 8 (no wrap!),
    // meaning opaque Z uses `nearer` (PASSES) rather than `in_front` (REJECTS).
    let key = test_key(8, 8, ColorTargetFormat::Rgba16);
    let z_key = test_z_key(0x40000, 8, 8);
    let prim_passthrough = CombineParams::from_wire(
        (15 << 20) | (16 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 16,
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
    );
    let tri_words: [u32; 8] = [
        (0x08u32 << 24) | (1 << 23) | (8 * 4),
        (8u32 << 16),
        (8u32 << 16),
        0,
        0,
        0,
        (8u32 << 16),
        0,
    ];
    let tri_bytes: Vec<u8> = tri_words.iter().flat_map(|w| w.to_be_bytes()).collect();
    let tri = crate::RawTriangle::decode(0x08, &tri_bytes).unwrap();
    // Draw 1: seed Z buffer to prim_z = 0x1000 and color to blue with full coverage.
    let seed_mode = OtherMode::from_wire(
        (3 << 6) | (3 << 4),
        (1 << 2) | (1 << 5) | (2 << 8),
    );
    let op_seed = RdpRawTriangleOp::try_new(
        key,
        seed_mode,
        tri,
        TexrectShading::new(
            prim_passthrough,
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0x0000_f8ff),
        ),
        TexrectBlendRegisters::default(),
        None,
        Some(crate::state::PrimDepth::from_wire(0x1000_0000)),
        full_scissor(8, 8),
    )
    .unwrap()
    .unwrap();
    // Draw 2: exact equal prim_z = 0x1000, opaque Z_CMP | Z_UPD, IM_RD, !AA_EN,
    // CVG_X_ALPHA, red with alpha = 0!
    let test_mode = OtherMode::from_wire(
        (3 << 6) | (3 << 4),
        (1 << 2) | (1 << 4) | (1 << 5) | (1 << 6) | (2 << 8) | (1 << 12),
    );
    let op_test = RdpRawTriangleOp::try_new(
        key,
        test_mode,
        tri,
        TexrectShading::new(
            prim_passthrough,
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0xf800_0000),
        ),
        TexrectBlendRegisters::default(),
        None,
        Some(crate::state::PrimDepth::from_wire(0x1000_0000)),
        full_scissor(8, 8),
    )
    .unwrap()
    .unwrap();

    let batch = RdpDrawBatch::try_new(
        key,
        vec![
            RdpDrawCommand::RawTriangle(op_seed),
            RdpDrawCommand::RawTriangle(op_test),
        ],
    )
    .unwrap();
    let mut cpu = CpuRdpRasterBackend::new();
    let mut surf = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut depth = cpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();
    let fence = cpu
        .submit_batch(&mut surf, RdpBatchDepthAttachment::Bound(&mut depth), &batch)
        .unwrap();
    let rb = cpu.readback_surface(&surf, fence.color_fence()).unwrap();
    assert_eq!(
        &rb.bytes[0..2],
        &0xf801u16.to_be_bytes(),
        "eff_cov=0 + mem_cov=8 does not wrap, so opaque equal-Z compare must pass and write red"
    );
    cpu.release_z_buffer(depth).unwrap();
    cpu.release_surface(surf).unwrap();
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn raw_triangle_sample_zero_owns_non_aa_pixels_on_cpu_and_gpu() {
    let (device, queue) = request_host_gpu_device();
    let mut gpu = super::gpu::GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let key = test_key(8, 8, ColorTargetFormat::Rgba16);
    let (low, high) = crate::wire_words::passthrough_combine(crate::wire_words::D_SLOT_PRIMITIVE);
    // x + y >= 8. Every pixel on x + y == 7 has partial coverage
    // but its first checkerboard sample lies outside.
    let tri = make_test_raw_triangle(0x08, true, 0, 8, 8, 8, 8, 8, -65536, 0, 0, None, None, None);
    for aa in [false, true] {
        let op = RdpRawTriangleOp::try_new(
            key,
            OtherMode::from_wire((3 << 6) | (3 << 4), u32::from(aa) << 3),
            tri,
            TexrectShading::new(
                CombineParams::from_wire(low, high),
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0xffff_ffff),
            ),
            TexrectBlendRegisters::default(),
            None,
            None,
            full_scissor(8, 8),
        )
        .unwrap()
        .unwrap();
        let batch = RdpDrawBatch::try_new(key, vec![RdpDrawCommand::RawTriangle(op)]).unwrap();
        let mut a = cpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut b = gpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let cf = cpu
            .submit_batch(&mut a, RdpBatchDepthAttachment::None, &batch)
            .unwrap();
        let gf = gpu
            .submit_batch(&mut b, RdpBatchDepthAttachment::None, &batch)
            .unwrap();
        let host = cpu.readback_surface(&a, cf.color_fence()).unwrap();
        let device = gpu.readback_surface(&b, gf.color_fence()).unwrap();
        assert_eq!(device.bytes, host.bytes);
        assert_eq!(device.coverage.cells(), host.coverage.cells());
        for (i, pixel) in device.bytes.chunks_exact(2).enumerate() {
            let x = i % 8;
            let y = i / 8;
            assert_eq!(
                pixel[0] == 255,
                x + y >= if aa { 7 } else { 8 },
                "{aa} {x} {y}"
            );
        }
        cpu.release_surface(a).unwrap();
        gpu.release_surface(b).unwrap();
    }
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn hw3b_r2_cvg_x_alpha_zero_alpha_opaque_z_matches_cpu_and_gpu() {
    use super::gpu::GpuRdpRasterBackend;
    use crate::combiner::CombineParams;
    use crate::state::{Color4, PrimColor};
    use crate::targets::fragment::TexrectShading;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let key = test_key(8, 8, ColorTargetFormat::Rgba16);
    let z_key = test_z_key(0x40000, 8, 8);
    let prim_passthrough = CombineParams::from_wire(
        (15 << 20) | (16 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 16,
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
    );
    let tri = make_test_raw_triangle(0x08, true, 0, 8, 8, 0, 8, 8, 0, 0, 0, None, None, None);
    let seed_mode = OtherMode::from_wire((3 << 6) | (3 << 4), (1 << 2) | (1 << 5) | (2 << 8));
    let op_seed = RdpRawTriangleOp::try_new(
        key,
        seed_mode,
        tri,
        TexrectShading::new(
            prim_passthrough,
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0x0000_f8ff),
        ),
        TexrectBlendRegisters::default(),
        None,
        Some(crate::state::PrimDepth::from_wire(0x1000_0000)),
        full_scissor(8, 8),
    )
    .unwrap()
    .unwrap();
    let test_mode = OtherMode::from_wire(
        (3 << 6) | (3 << 4),
        (1 << 2) | (1 << 4) | (1 << 5) | (1 << 6) | (2 << 8) | (1 << 12),
    );
    let op_test = RdpRawTriangleOp::try_new(
        key,
        test_mode,
        tri,
        TexrectShading::new(
            prim_passthrough,
            Color4::from_wire(0),
            PrimColor::from_wire(0, 0xf800_0000),
        ),
        TexrectBlendRegisters::default(),
        None,
        Some(crate::state::PrimDepth::from_wire(0x1000_0000)),
        full_scissor(8, 8),
    )
    .unwrap()
    .unwrap();
    let batch = RdpDrawBatch::try_new(
        key,
        vec![
            RdpDrawCommand::RawTriangle(op_seed),
            RdpDrawCommand::RawTriangle(op_test),
        ],
    )
    .unwrap();

    let mut cpu_surf = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut gpu_surf = gpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut cpu_z = cpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();
    let mut gpu_z = gpu.create_z_buffer(z_key, DepthSeed::MaxDepth).unwrap();

    let cf = cpu
        .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::Bound(&mut cpu_z), &batch)
        .unwrap();
    let gf = gpu
        .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::Bound(&mut gpu_z), &batch)
        .unwrap();
    let cpu_rb = cpu.readback_surface(&cpu_surf, cf.color_fence()).unwrap();
    let gpu_rb = gpu.readback_surface(&gpu_surf, gf.color_fence()).unwrap();
    assert_eq!(gpu_rb.bytes, cpu_rb.bytes);
    assert_eq!(gpu_rb.coverage.cells(), cpu_rb.coverage.cells());
    assert_eq!(&gpu_rb.bytes[0..2], &0xf801u16.to_be_bytes());
    gpu.release_z_buffer(gpu_z).unwrap();
    gpu.release_surface(gpu_surf).unwrap();
    cpu.release_z_buffer(cpu_z).unwrap();
    cpu.release_surface(cpu_surf).unwrap();
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn copy_rgba5551_alpha_compare_matches_cpu_and_gpu_compute() {
    use super::gpu::GpuRdpRasterBackend;
    use crate::combiner::CombineParams;
    use crate::state::{Color4, PrimColor};
    use crate::targets::fragment::TexrectShading;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let key = test_key(8, 4, ColorTargetFormat::Rgba16);
    // Build an 8x4 RGBA5551 texture with alternating opaque (alpha=1) and
    // transparent (alpha=0) texels so (0,0) is opaque green (0x07c1) and
    // (1,0) is transparent black (0x0000).
    let (mut tmem_proj, tile) = {
        let (snap, binding) = make_rgba16_tmem_snapshot(8, 4, 1);
        (*snap.projection(), binding)
    };
    let line_words = (8usize * 2).div_ceil(8);
    let row_bytes = line_words * 8;
    for y in 0..4usize {
        for x in 0..8usize {
            let px: u16 = match (x + y) % 4 {
                0 => 0x07c1, // opaque green (alpha=1)
                1 => 0x0000, // transparent black (alpha=0)
                2 => 0xffff, // opaque white (alpha=1)
                _ => 0xf800, // transparent red (alpha=0)
            };
            let mut addr = y * row_bytes + x * 2;
            if y % 2 == 1 {
                addr ^= 4;
            }
            let [hi, lo] = px.to_be_bytes();
            tmem_proj.bytes[addr] = hi;
            tmem_proj.bytes[addr + 1] = lo;
        }
    }
    let tmem = TmemSnapshot::new(tmem_proj);

    let bg_fill = RdpFillRectOp::try_new(
        key,
        fill_other_mode(),
        FillColor::from_wire(0x003f_003f),
        crate::FillRectangle::from_wire_fields(0, 0, 7 * 4, 3 * 4),
        full_scissor(8, 4),
    )
    .unwrap()
    .unwrap();
    let draw = TexrectDraw::try_from_viewport_and_texcoords(
        RectViewportPixels {
            left: 0,
            top: 0,
            right: 8,
            bottom: 4,
        },
        [0.0, 0.0],
        [8.0, 4.0],
    )
    .unwrap();
    // G_CC_DECALRGBA in both cycles: (0 - 0)*0 + TEXEL0 (color and alpha).
    let tex0_passthrough = CombineParams::from_wire(0x00ff_ffff, 0xfffc_f279);

    let cases: [(&str, OtherMode, u32); 4] = [
        // Copy + Threshold with unset blend_color.a == 0 -> alpha=0 discarded, alpha=1 written.
        ("copy_threshold_zero", OtherMode::from_wire((2 << 20) | (3 << 6) | (3 << 4), 1), 0x0000_0000),
        // Copy + Threshold with blend_color.a == 255 -> alpha=0 discarded, alpha=1 still written.
        ("copy_threshold_max", OtherMode::from_wire((2 << 20) | (3 << 6) | (3 << 4), 1), 0x0000_00ff),
        // Copy + None -> alpha=0 NOT discarded.
        ("copy_none", OtherMode::from_wire((2 << 20) | (3 << 6) | (3 << 4), 0), 0x0000_0000),
        // 1-cycle + Threshold + blend_color.a == 0 -> 0 >= 0 passes, alpha=0 written.
        ("one_cycle_threshold_zero", OtherMode::from_wire((3 << 6) | (3 << 4), 1), 0x0000_0000),
    ];

    for (name, mode, blend_wire) in cases {
        let mut regs = TexrectBlendRegisters::default();
        regs.blend_color = Color4::from_wire(blend_wire);
        let op = RdpTexRectOp::try_new(
            mode,
            draw,
            crate::targets::TexrectTileBindings::single(tile),
            tmem.clone(),
            TextureLutMode::Disabled,
            TexrectShading::new(
                tex0_passthrough,
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0),
            ),
            regs,
            Some(full_scissor(8, 4)),
        )
        .unwrap();
        let batch = RdpDrawBatch::try_new(
            key,
            vec![
                RdpDrawCommand::FillRect(bg_fill),
                RdpDrawCommand::TexRect(op),
            ],
        )
        .unwrap();
        let mut cpu_surf = cpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut gpu_surf = gpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let cf = cpu
            .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap();
        let gf = gpu
            .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap();
        let cpu_rb = cpu.readback_surface(&cpu_surf, cf.color_fence()).unwrap();
        let gpu_rb = gpu.readback_surface(&gpu_surf, gf.color_fence()).unwrap();
        assert_eq!(gpu_rb.bytes, cpu_rb.bytes, "case {name}: GPU/CPU byte mismatch");
        assert_eq!(
            gpu_rb.coverage.cells(),
            cpu_rb.coverage.cells(),
            "case {name}: GPU/CPU coverage mismatch"
        );
        // make_rgba16_tmem_snapshot sets alpha bit iff (x + y) % 2 == 0, so pixel (1,0) has alpha=0
        // and pixel (0,0) has alpha=1.
        let p00 = u16::from_be_bytes([gpu_rb.bytes[0], gpu_rb.bytes[1]]);
        let p10 = u16::from_be_bytes([gpu_rb.bytes[2], gpu_rb.bytes[3]]);
        assert_ne!(p00, 0x003f, "case {name}: opaque texel (0,0) must overwrite BG");
        if name == "copy_threshold_zero" || name == "copy_threshold_max" {
            assert_eq!(p10, 0x003f, "case {name}: transparent texel (1,0) must preserve BG");
        } else {
            assert_ne!(p10, 0x003f, "case {name}: transparent texel (1,0) must overwrite BG");
        }
        cpu.release_surface(cpu_surf).unwrap();
        gpu.release_surface(gpu_surf).unwrap();
    }

    // CI8 + RGBA16 TLUT + Copy + Threshold + blend_color.a == 0:
    // matches fn64-render-reference (`blend.rs:131-149`), where only direct
    // RGBA16 tiles use the 1-bit alpha-key shortcut; CI8+TLUT retains 8-bit
    // threshold (`0 >= 0 == true`) on both CPU and GPU compute.
    {
        let (mut ci_proj, ci_tile) = {
            let (snap, binding) = make_ci8_tlut_snapshot(8, 4);
            (*snap.projection(), binding)
        };
        // Set index 0 to transparent black (0x0000) and index 1 to opaque green (0x07c1).
        for (idx, word) in [(0usize, 0x0000u16), (1usize, 0x07c1u16)] {
            let [hi, lo] = word.to_be_bytes();
            let base = 0x0800 + idx * 8;
            for copy in 0..4 {
                ci_proj.bytes[base + copy * 2] = hi;
                ci_proj.bytes[base + copy * 2 + 1] = lo;
            }
        }
        // Row 0 texels: x=0 -> index 1 (opaque green), x=1 -> index 0 (transparent black).
        ci_proj.bytes[0] = 1;
        ci_proj.bytes[1] = 0;
        let ci_tmem = TmemSnapshot::new(ci_proj);

        let ci_mode = OtherMode::from_wire((2 << 20) | (2 << 14) | (3 << 6) | (3 << 4), 1);
        let op = RdpTexRectOp::try_new(
            ci_mode,
            draw,
            crate::targets::TexrectTileBindings::single(ci_tile),
            ci_tmem,
            TextureLutMode::Rgba16,
            TexrectShading::new(
                tex0_passthrough,
                Color4::from_wire(0),
                PrimColor::from_wire(0, 0),
            ),
            TexrectBlendRegisters::default(),
            Some(full_scissor(8, 4)),
        )
        .unwrap();
        let batch = RdpDrawBatch::try_new(
            key,
            vec![
                RdpDrawCommand::FillRect(bg_fill),
                RdpDrawCommand::TexRect(op),
            ],
        )
        .unwrap();
        let mut cpu_surf = cpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let mut gpu_surf = gpu
            .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
            .unwrap();
        let cf = cpu
            .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap();
        let gf = gpu
            .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::None, &batch)
            .unwrap();
        let cpu_rb = cpu.readback_surface(&cpu_surf, cf.color_fence()).unwrap();
        let gpu_rb = gpu.readback_surface(&gpu_surf, gf.color_fence()).unwrap();
        assert_eq!(gpu_rb.bytes, cpu_rb.bytes, "CI8+TLUT Copy GPU/CPU byte mismatch");
        assert_eq!(
            gpu_rb.coverage.cells(),
            cpu_rb.coverage.cells(),
            "CI8+TLUT Copy GPU/CPU coverage mismatch"
        );
        let p00 = u16::from_be_bytes([gpu_rb.bytes[0], gpu_rb.bytes[1]]);
        let p10 = u16::from_be_bytes([gpu_rb.bytes[2], gpu_rb.bytes[3]]);
        assert_eq!(p00, 0x07c1, "CI8+TLUT Copy opaque texel (0,0)");
        assert_eq!(
            p10, 0x0001,
            "CI8+TLUT Copy alpha=0 texel (1,0) passes 0 >= 0 matching reference"
        );
        cpu.release_surface(cpu_surf).unwrap();
        gpu.release_surface(gpu_surf).unwrap();
    }
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn gpu_and_cpu_texrect_lod_fraction_parity() {
    use super::gpu::GpuRdpRasterBackend;

    let (device, queue) = request_host_gpu_device();
    let mut gpu = GpuRdpRasterBackend::new(device, queue);
    let mut cpu = CpuRdpRasterBackend::new();
    let key = test_key(32, 16, ColorTargetFormat::Rgba16);

    let (tmem, tile0) = make_rgba16_tmem_snapshot(8, 8, 1);
    let (_, tile1) = make_rgba16_tmem_snapshot(8, 8, 2);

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
        CombineParams::from_wire(w0, w1)
    };

    // 1. Constant LOD_FRACTION: TwoCycle + G_TL_LOD + Clamp trilinear combiner
    //    (TEXEL1 - TEXEL0) * LOD_FRACTION + TEXEL0, then (PRIM - ENV) * COMBINED + ENV.
    let trilinear_clamp = RdpTexRectOp::try_new(
        OtherMode::from_wire((1 << 20) | (1 << 16) | (3 << 6) | (3 << 4), 2 << 8),
        TexrectDraw::try_from_planned_wire(
            RectViewportPixels { left: 0, top: 0, right: 16, bottom: 8 },
            0, 0, 1024, 1024, false, false, 0, 0,
        )
        .unwrap(),
        crate::targets::TexrectTileBindings::new(Some(tile0), Some(tile1)),
        tmem.clone(),
        TextureLutMode::Disabled,
        TexrectShading::new(
            pack_combine([2, 1, 13, 1], [2, 1, 0, 1], [3, 5, 0, 5], [7, 7, 7, 0]),
            Color4::from_wire(0x2040_60ff),
            PrimColor::from_wire(0, 0xe0d0_c0ff),
        ),
        TexrectBlendRegisters::default(),
        Some(full_scissor(32, 16)),
    )
    .unwrap();

    // 2. Per-pixel fractional Sharpen LOD_FRACTION on GPU compute:
    //    (TEXEL0 - ENV) * LOD_FRACTION + PRIM, dsdx = 500, min_lod = 10, unflipped & flipped.
    let sharpen_combine = pack_combine([1, 5, 13, 3], [7, 7, 7, 1], [15, 15, 31, 0], [7, 7, 7, 0]);
    let sharpen_frac = RdpTexRectOp::try_new(
        OtherMode::from_wire((1 << 20) | (1 << 16) | (1 << 17) | (3 << 6) | (3 << 4), 2 << 8),
        TexrectDraw::try_from_planned_wire(
            RectViewportPixels { left: 16, top: 0, right: 32, bottom: 8 },
            0, 0, 500, 0, false, false, 0, 0,
        )
        .unwrap(),
        crate::targets::TexrectTileBindings::single(tile0),
        tmem.clone(),
        TextureLutMode::Disabled,
        TexrectShading::new(
            sharpen_combine,
            Color4::from_wire(0x6080_40ff),
            PrimColor::from_wire(10 << 8, 0xc090_b0ff),
        ),
        TexrectBlendRegisters::default(),
        Some(full_scissor(32, 16)),
    )
    .unwrap();

    // 3. Per-pixel fractional Detail LOD_FRACTION on GPU compute with invariant
    //    tile selection (dsdx = 1500 stays >= 32, so tile0 = tile1 = successor)
    //    and flipped axes, plus Alpha C threshold compare.
    let detail_frac_flipped = RdpTexRectOp::try_new(
        OtherMode::from_wire((1 << 20) | (1 << 16) | (2 << 17) | (3 << 6) | (3 << 4), (2 << 8) | 1),
        TexrectDraw::try_from_planned_wire(
            RectViewportPixels { left: 0, top: 8, right: 16, bottom: 16 },
            0, 0, 1500, 0, false, true, 0, 0,
        )
        .unwrap(),
        crate::targets::TexrectTileBindings::new(Some(tile1), Some(tile0)),
        tmem.clone(),
        TextureLutMode::Disabled,
        TexrectShading::new(
            pack_combine([1, 5, 13, 5], [3, 5, 0, 5], [15, 15, 31, 0], [7, 7, 7, 0]),
            Color4::from_wire(0x2040_6000),
            PrimColor::from_wire(0, 0xf8f8_f8ff),
        ),
        TexrectBlendRegisters::new(Color4::from_wire(0x0000_0080), Color4::from_wire(0)),
        Some(full_scissor(32, 16)),
    )
    .unwrap();

    // 4. TwoCycle + G_TL_TILE single-tile reading LOD_FRACTION on GPU compute.
    let two_cycle_tile_lod = RdpTexRectOp::try_new(
        OtherMode::from_wire((1 << 20) | (3 << 6) | (3 << 4), 2 << 8),
        TexrectDraw::try_from_planned_wire(
            RectViewportPixels { left: 16, top: 8, right: 32, bottom: 16 },
            0, 0, 1024, 1024, false, false, 0, 0,
        )
        .unwrap(),
        crate::targets::TexrectTileBindings::single(tile0),
        tmem,
        TextureLutMode::Disabled,
        TexrectShading::new(
            pack_combine([1, 5, 13, 5], [7, 7, 7, 1], [15, 15, 31, 0], [7, 7, 7, 0]),
            Color4::from_wire(0x1020_30ff),
            PrimColor::from_wire(0, 0xffff_ffff),
        ),
        TexrectBlendRegisters::default(),
        Some(full_scissor(32, 16)),
    )
    .unwrap();

    let batch = RdpDrawBatch::try_new(
        key,
        vec![
            RdpDrawCommand::TexRect(trilinear_clamp),
            RdpDrawCommand::TexRect(sharpen_frac),
            RdpDrawCommand::TexRect(detail_frac_flipped),
            RdpDrawCommand::TexRect(two_cycle_tile_lod),
        ],
    )
    .unwrap();

    let mut cpu_surf = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut gpu_surf = gpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();

    let cf = cpu
        .submit_batch(&mut cpu_surf, RdpBatchDepthAttachment::None, &batch)
        .unwrap()
        .color_fence();
    let gf = gpu
        .submit_batch(&mut gpu_surf, RdpBatchDepthAttachment::None, &batch)
        .unwrap()
        .color_fence();
    let cpu_rb = cpu.readback_surface(&cpu_surf, cf).unwrap();
    let gpu_rb = gpu.readback_surface(&gpu_surf, gf).unwrap();
    assert_eq!(gpu_rb.bytes, cpu_rb.bytes);
    assert_eq!(gpu_rb.coverage.cells(), cpu_rb.coverage.cells());
    // Confirm the sharpen fractional region actually varies across pixels.
    let mut distinct = std::collections::BTreeSet::new();
    for x in 16..32 {
        let off = x * 2;
        distinct.insert([gpu_rb.bytes[off], gpu_rb.bytes[off + 1]]);
    }
    assert!(distinct.len() >= 2, "expected fractional sharpen pixels to vary");

    gpu.release_surface(gpu_surf).unwrap();
    cpu.release_surface(cpu_surf).unwrap();
}
