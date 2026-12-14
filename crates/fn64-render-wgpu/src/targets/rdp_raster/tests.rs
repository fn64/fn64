#[cfg(feature = "host-gpu-tests")]
use fn64_render::{
    NeutralImageFormat, NeutralPixelSize, NeutralTileAddressMode, NeutralTileDescriptor,
    NeutralTileSize, RectViewportPixels,
};
use fn64_render_ir::PhysicalMemoryLayout;

use super::cpu::CpuRdpRasterBackend;
use super::{
    ColorDepthSurfaceHandle, DepthToggle, RdpDrawBatch, RdpDrawCommand, RdpFillRectOp,
    RdpRasterBackend, RdpRasterError, ReadbackFence, SurfaceResidency, SurfaceSeed,
};
#[cfg(feature = "host-gpu-tests")]
use super::{RdpTexRectOp, TmemSnapshot};
#[cfg(feature = "host-gpu-tests")]
use crate::combiner::CombineParams;
use crate::state::{CoverageDestination, DepthMode as StateDepthMode, FillColor, OtherMode};
#[cfg(feature = "host-gpu-tests")]
use crate::state::{Color4, PrimColor};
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
    let layout = PhysicalMemoryLayout::try_new(8 * 1024 * 1024).unwrap();
    ColorTargetKey::try_new(
        layout.address(0x10000).unwrap(),
        ColorTargetExtent::try_new(width, height).unwrap(),
        format,
    )
    .unwrap()
}

fn fill_other_mode() -> OtherMode {
    // CycleType::Fill = bits 52..53 (high word bits 20..21 = 3).
    OtherMode::from_wire(3 << 20, 0)
}

#[cfg(feature = "host-gpu-tests")]
fn one_cycle_point_other_mode() -> OtherMode {
    // CycleType::OneCycle = 0, TextureFilter::Point = 0, AlphaDither::Disabled (high bits 4..5 = 3),
    // CVG_DST_FULL (low bits 8..9 = 2).
    OtherMode::from_wire(3 << 4, 2 << 8)
}

#[cfg(feature = "host-gpu-tests")]
fn one_cycle_bilerp_other_mode() -> OtherMode {
    // CycleType::OneCycle = 0, TextureFilter::Bilinear = 2 (high bits 12..13 = 2),
    // AlphaDither::Disabled (high bits 4..5 = 3), CVG_DST_FULL.
    OtherMode::from_wire((2 << 12) | (3 << 4), 2 << 8)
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
        cpu_b.submit_batch(&mut surf, &batch),
        Err(RdpRasterError::BackendMismatch { .. })
    ));
    let fence1: ReadbackFence = cpu_a.submit_batch(&mut surf, &batch).unwrap();
    let fence2: ReadbackFence = cpu_a.submit_batch(&mut surf, &batch).unwrap();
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
            SurfaceSeed::ExistingBytes {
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
            SurfaceSeed::ExistingBytes {
                bytes: &bad_bytes,
                coverage: &rb.coverage,
            },
        ),
        Err(RdpRasterError::InconsistentSeedCoverage { pixel: 0 })
    ));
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
        let cpu_f = cpu.submit_batch(&mut cpu_surf, &batch).unwrap();
        let gpu_f = gpu.submit_batch(&mut gpu_surf, &batch).unwrap();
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
                left: 2,
                top: 2,
                right: 10,
                bottom: 10,
            },
            [0.0, 0.0],
            [8.0, 8.0],
        )
        .unwrap();
        let copy_texrect = RdpTexRectOp::try_new(
            OtherMode::from_wire(2 << 20, 1), // Copy + AlphaCompare::Threshold
            copy_draw,
            tile0,
            None,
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
            tile1,
            None,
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
            tile_ci8,
            None,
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

        let batch = RdpDrawBatch::try_new(
            key,
            vec![
                RdpDrawCommand::FillRect(bg_fill),
                RdpDrawCommand::FillRect(accent_fill),
                RdpDrawCommand::TexRect(copy_texrect),
                RdpDrawCommand::TexRect(one_texrect),
                RdpDrawCommand::TexRect(two_cycle_texrect),
            ],
        )
        .unwrap();

        let waits_before = gpu.sync_wait_total();
        let cpu_fence = cpu.submit_batch(&mut cpu_surf, &batch).unwrap();
        let gpu_fence = gpu.submit_batch(&mut gpu_surf, &batch).unwrap();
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
        let gpu_fence2 = gpu.submit_batch(&mut gpu_surf, &batch).unwrap();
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
                        SurfaceSeed::ExistingBytes {
                            bytes: &seed_bytes,
                            coverage: &seed_cov,
                        },
                    )
                    .unwrap();
                let mut gpu_surf = gpu
                    .create_surface(
                        key,
                        SurfaceSeed::ExistingBytes {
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
                        tile,
                        None,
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
                let cpu_fence = cpu.submit_batch(&mut cpu_surf, &batch).unwrap();
                let gpu_fence = gpu.submit_batch(&mut gpu_surf, &batch).unwrap();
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
        tile,
        None,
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
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(avg_op)]).unwrap(),
        ),
        Err(RdpRasterError::GpuUnsupported(_))
    ));

    // 2. Non-passthrough blender with image_read OFF + aa_en ON (`non_exact_blend_enabled = true`) refused upfront!
    // Cycle 0 blender: P=COMBINED(0), A=COMBINED(0), M=FOG(2), B=1-A(0) -> dual-source blend when enabled.
    let aa_blend_low = (1u32 << 3) | (2u32 << 8) | (2u32 << 22);
    let aa_blend_op = RdpTexRectOp::try_new(
        OtherMode::from_wire(3u32 << 4, aa_blend_low),
        small_draw,
        tile,
        None,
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
        ia16_tile,
        None,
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
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(ia16_op)]).unwrap(),
        ),
        Err(RdpRasterError::GpuUnsupported(_))
    ));

    // 4. Sticky per-surface TMEM error status: an invalid TMEM read in batch 1 is NOT erased by
    // a subsequent clean fill in batch 2, and does NOT taint a second independent surface!
    let invalid_tmem = TmemSnapshot::new(TmemGpuProjection {
        bytes: [0u8; fn64_render_ir::TMEM_BYTES as usize],
        validity_words: [0u32; TMEM_VALIDITY_WORDS], // all bytes invalid!
    });
    let bad_tmem_op = RdpTexRectOp::try_new(
        one_cycle_point_other_mode(),
        small_draw,
        tile,
        None,
        invalid_tmem,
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
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::TexRect(bad_tmem_op)]).unwrap(),
        )
        .unwrap();
    let bad_f2 = gpu
        .submit_batch(
            &mut gpu_surf,
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(clean_fill)]).unwrap(),
        )
        .unwrap();
    let clean_f = gpu
        .submit_batch(
            &mut clean_surf,
            &RdpDrawBatch::try_new(key, vec![RdpDrawCommand::FillRect(clean_fill)]).unwrap(),
        )
        .unwrap();
    // Surface 1 still fails loudly despite the clean batch 2!
    assert!(matches!(
        gpu.readback_surface(&gpu_surf, bad_f2),
        Err(RdpRasterError::GpuReadback(_))
    ));
    // Surface 2 is completely unaffected!
    assert!(gpu.readback_surface(&clean_surf, clean_f).is_ok());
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
    let mut cpu_surf = cpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();
    let mut gpu_surf = gpu
        .create_surface(key, SurfaceSeed::ZeroedFullCoverage)
        .unwrap();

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
            tile,
            None,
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
        last_cpu_fence = Some(cpu.submit_batch(&mut cpu_surf, &batch).unwrap());
        if i >= 10 {
            cpu_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }

    let mut gpu_submit_ms = Vec::with_capacity(180);
    let mut last_gpu_fence = None;
    let total_t0 = Instant::now();
    for i in 0..190 {
        let t0 = Instant::now();
        last_gpu_fence = Some(gpu.submit_batch(&mut gpu_surf, &batch).unwrap());
        if i >= 10 {
            gpu_submit_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    assert_eq!(gpu.sync_wait_total(), 0);

    // Final fence-guarded readback measures full GPU completion AND proves bit-exact output.
    let cpu_rb = cpu
        .readback_surface(&cpu_surf, last_cpu_fence.unwrap())
        .unwrap();
    let gpu_rb = gpu
        .readback_surface(&gpu_surf, last_gpu_fence.unwrap())
        .unwrap();
    let total_with_drain_ms = total_t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(gpu_rb.bytes, cpu_rb.bytes);
    assert_eq!(gpu_rb.coverage.cells(), cpu_rb.coverage.cells());

    eprintln!(
        "[bench-180-frames 320x240 FillRect+16xTexRect] CPU p50={:.3}ms p95={:.3}ms | GPU-resident submit p50={:.3}ms p95={:.3}ms amortized_with_gpu_drain={:.3}ms/frame submit_sync_waits=0",
        percentile(&mut cpu_ms, 0.50),
        percentile(&mut cpu_ms, 0.95),
        percentile(&mut gpu_submit_ms, 0.50),
        percentile(&mut gpu_submit_ms, 0.95),
        total_with_drain_ms / 190.0,
    );
}
