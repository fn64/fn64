//! End-to-end raw-DPC per-pixel LOD: a perspective textured triangle whose
//! LOD walks a solid mip chain, executed through `execute_raw_dpc`.
//! - Trilinear clamp, sharpen and detail draws.
//! - A `LOD_FRACTION`-only program.
//! - The lazy unbound-tile rule.
//! - The by-name refusals.
//! - A differential against `ReferenceBackend`.
//!
//! The expected rows are derived by hand from paraLLEl-RDP (MIT)
//! `texture.h` `compute_lod_2cycle` and `perspective.h`
//! `perspective_divide`; see `targets/raw_triangle/lod.rs`.

use super::*;
use fn64_runtime::{RdramAddr, RdramView, RdramViewMut};

const W: u32 = FILL_TARGET_WIDTH;
const H: u32 = FILL_TARGET_HEIGHT;
const FB_ADDR: u32 = FILL_TARGET_ADDRESS;
const FB_BYTES: usize = (W * H * 2) as usize;
const TEX_ADDR: u32 = 0x0000_3000;
const REFERENCE_COMMAND_START: u32 = 0x0000_3800;

/// The trilinear combine: cycle 0 `(TEXEL1 - TEXEL0) * LOD_FRACTION + TEXEL0`
/// for colour and alpha, cycle 1 `COMBINED * SHADE` colour and `COMBINED`
/// alpha.
const TRILINEAR_COMBINE: [u32; 2] = set_combine(0x0026_a004, 0x1ffc_93f8);

/// 2-cycle | `G_TL_LOD` | `G_TP_PERSP` | `G_TC_FILT` | colour and alpha
/// dither disabled.
const OTHER_MODE_HIGH: u32 = (1 << 20) | (1 << 16) | (1 << 19) | (6 << 9) | 0xf0;
const OTHER_MODE_LOW: u32 = 0x0f0a_0000;
const TWO_CYCLE: u32 = 1 << 20;
const TEX_LOD: u32 = 1 << 16;
const DETAIL_SHARPEN: u32 = 1 << 17;
const DETAIL_DETAIL: u32 = 1 << 18;

/// Five-bit RGB per level. 28 and 4 expand to 231 and 33, so a 50% blend
/// (132) and the shade multiply's `255/256` both land mid-bucket.
const LEVEL_RGB: [[u16; 3]; 4] = [[28, 4, 4], [4, 28, 4], [4, 4, 28], [28, 28, 4]];

/// Primitive and environment colours for the programs that read no texel:
/// 231 and 33 per channel, opaque.
const PRIM_RGBA: u32 = 0xe7e7_e7ff;
const ENV_RGBA: u32 = 0x2121_21ff;

fn level_texel(level: usize) -> u16 {
    let [r, g, b] = LEVEL_RGB[level];
    (r << 11) | (g << 6) | (b << 1) | 1
}

/// RGBA16, line 1 (one 64-bit TMEM word per four-texel row), mask 2 in S and T.
fn sample_descriptor(tile: u32, tmem: u32) -> [u32; 2] {
    [
        word(0x35, (2 << 19) | (1 << 9) | tmem),
        (tile << 24) | (2 << 14) | (2 << 4),
    ]
}

/// Four solid 4x4 RGBA16 levels stored back to back: TMEM words 0, 4, 8, 12.
fn mip_chain_logical() -> Vec<u8> {
    (0..4)
        .flat_map(|level| std::iter::repeat_n(level_texel(level), 16))
        .flat_map(u16::to_be_bytes)
        .collect()
}

/// Which plane carries S's 24-unit step: the X neighbour (`dS/dx`) or the
/// Y neighbour (`dS/dy`, the plane only the LOD stage reads).
#[derive(Clone, Copy)]
enum SStep {
    PerPixel,
    PerScanline,
}

/// One raw-DPC stream: a single textured, shaded perspective triangle over a
/// solid four-level chain whose tile `n` holds level `n`.
#[derive(Clone)]
struct LodStream {
    other_mode_high: u32,
    combine: [u32; 2],
    bound_tiles: Vec<u32>,
    rows: std::ops::Range<i16>,
    s_step: SStep,
}

impl LodStream {
    fn trilinear() -> Self {
        Self {
            other_mode_high: OTHER_MODE_HIGH,
            combine: TRILINEAR_COMBINE,
            bound_tiles: vec![0, 1, 2, 3],
            rows: 1..8,
            s_step: SStep::PerPixel,
        }
    }

    /// W is `0x8000 - 0x1000 * row` on every row the triangle covers, so row
    /// 1 is `0x7000`, row 4 `0x4000`, row 6 `0x2000` and row 7 `0x1000`. S
    /// steps by 24 S10.5 units along one neighbour; T and every other step
    /// are zero, so that neighbour alone sets `max_d`.
    fn words(&self) -> Vec<u32> {
        let mut words = Vec::new();
        words.extend([word(0x2f, self.other_mode_high), OTHER_MODE_LOW]);
        words.extend(set_color_image_rgba16());
        words.extend([word(0x2d, 0), ((W << 2) << 12) | (H << 2)]);
        words.extend(set_prim_color(0, 0, PRIM_RGBA));
        words.extend([word(SET_ENV_COLOR, 0), ENV_RGBA]);
        words.extend(self.combine);
        words.extend(set_texture_image(0, 2, 4, TEX_ADDR));
        words.extend(set_tile(7, 0, 0));
        words.extend(load_sync());
        words.extend([word(LOAD_BLOCK, 0), (7 << 24) | (63 << 12) | 2048]);
        for &level in &self.bound_tiles {
            words.extend(sample_descriptor(level, level * 4));
            words.extend(set_tile_size_words(level, 3 << 2, 3 << 2));
        }
        let (dx, dy) = match self.s_step {
            SStep::PerPixel => ([24 << 16, 0, 0, 0], [0; 4]),
            SStep::PerScanline => ([0; 4], [24 << 16, 0, 0, 0]),
        };
        words.extend(
            crate::rdp_harness::Tri::flat()
                .left_major()
                .tile(0)
                .level(2)
                .edges(2.0, 14.0)
                .rows(self.rows.clone())
                .shade([255 << 16; 4], [0; 4], [0; 4], [0; 4])
                .texture_planes(
                    [
                        0,
                        0,
                        (0x8000 - 0x1000 * i32::from(self.rows.start)) << 16,
                        0,
                    ],
                    dx,
                    [0, 0, -(0x1000 << 16), 0],
                    dy,
                )
                .words(),
        );
        words
    }
}

fn trilinear_words() -> Vec<u32> {
    LodStream::trilinear().words()
}

fn seeded_rdram() -> Vec<u8> {
    let mut storage = vec![0u8; 0x0004_0000];
    let seed: Vec<u8> = (0..(W * H)).flat_map(|_| 0x0001u16.to_be_bytes()).collect();
    RdramViewMut::from_storage(&mut storage)
        .write_logical_bytes(RdramAddr::from_offset(FB_ADDR), &seed);
    RdramViewMut::from_storage(&mut storage)
        .write_logical_bytes(RdramAddr::from_offset(TEX_ADDR), &mip_chain_logical());
    storage
}

fn reference_framebuffer(words: &[u32]) -> Vec<u8> {
    let mut storage = seeded_rdram();
    for (i, &w) in words.iter().enumerate() {
        let off = REFERENCE_COMMAND_START as usize + i * 4;
        storage[off..off + 4].copy_from_slice(&w.to_ne_bytes());
    }
    let mut backend = fn64_render_reference::ReferenceBackend::new();
    backend
        .create(&fn64_render::RenderConfig {
            width: W,
            height: H,
            tv_type: fn64_runtime::TvType::default(),
        })
        .unwrap();
    backend
        .process_rdp_commands(
            &mut storage,
            REFERENCE_COMMAND_START,
            REFERENCE_COMMAND_START + (words.len() * 4) as u32,
            FB_ADDR,
            true,
        )
        .unwrap();
    let mut framebuffer = vec![0u8; FB_BYTES];
    RdramView::from_storage(&storage)
        .copy_logical_bytes(RdramAddr::from_offset(FB_ADDR), &mut framebuffer);
    framebuffer
}

fn wgpu_framebuffer(words: Vec<u32>) -> Vec<u8> {
    wgpu_execute(words).expect("a 2-cycle G_TL_LOD trilinear raw triangle must execute, not refuse")
}

/// Plans and executes `words`; `Err` carries the execution refusal's text.
fn wgpu_execute(words: Vec<u32>) -> Result<Vec<u8>, String> {
    let mut storage = seeded_rdram();
    let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
    configure_fill_target_height(&mut backend);
    let planned = backend
        .plan_raw_dpc(session.plan_request(capture(words)))
        .expect("the LOD raw triangle stream must plan");
    let reads = DeferredGuestReadCapture::new(
        planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                let mut bytes = vec![0u8; read.range().len() as usize];
                RdramView::from_storage(&storage).copy_logical_bytes(
                    RdramAddr::from_offset(read.range().start().get()),
                    &mut bytes,
                );
                CapturedGuestRead::try_new(*read, bytes).unwrap()
            })
            .collect(),
    );
    let bound = session.finalize_and_submit(planned, reads).unwrap();
    let submission = bound.submission();
    let prepared = backend
        .execute_raw_dpc(bound)
        .map_err(|error| error.to_string())?;
    let staged = backend.staged_guest_render_target_writes(submission);
    let ranges: Vec<_> = staged
        .iter()
        .map(|write| match write.access().region() {
            fn64_render_ir::ResourceRegion::Rdram { range, .. } => range,
            other => panic!("expected an RDRAM write, got {other:?}"),
        })
        .collect();
    let committed = session
        .commit_guest_render_target_writes(prepared, staged)
        .unwrap();
    for (range, bytes) in ranges.iter().zip(
        backend
            .committed_guest_render_target_bytes(submission)
            .iter(),
    ) {
        RdramViewMut::from_storage(&mut storage)
            .write_logical_bytes(RdramAddr::from_offset(range.start().get()), bytes);
    }
    let mut fabric = admitted_fabric();
    let token = fabric.pending_dpc_submission().unwrap().token;
    let ready = fabric.prepare_dpc_commit(token).unwrap();
    backend.publish_raw_dpc(session.seal_publication(committed, ready).unwrap());
    let mut framebuffer = vec![0u8; FB_BYTES];
    RdramView::from_storage(&storage)
        .copy_logical_bytes(RdramAddr::from_offset(FB_ADDR), &mut framebuffer);
    Ok(framebuffer)
}

fn rgb5(framebuffer: &[u8], x: u32, y: u32) -> [u16; 3] {
    let at = ((y * W + x) * 2) as usize;
    let pixel = u16::from_be_bytes([framebuffer[at], framebuffer[at + 1]]);
    [
        (pixel >> 11) & 0x1f,
        (pixel >> 6) & 0x1f,
        (pixel >> 1) & 0x1f,
    ]
}

/// Rows whose `max_d` is exact: W is a power of two there, so
/// `perspective_divide` is an exact shift of S's 24-unit step.
///
/// - row 1, W 0x7000: `max_d` 27 < 32 magnifies; tile0 = tile1 = level 0.
/// - row 4, W 0x4000: `max_d` 48, `mip_base` 0, `lod_frac` 0x80: L0/L1 50%.
/// - row 6, W 0x2000: `max_d` 96, `mip_base` 1, `lod_frac` 0x80: L1/L2 50%.
/// - row 7, W 0x1000: `max_d` 192, `mip_base` 2 >= max level 2: distant, L2.
const EXPECTED_ROWS: [(u32, [u16; 3]); 4] = [
    (1, [28, 4, 4]),
    (4, [16, 16, 4]),
    (6, [4, 16, 16]),
    (7, [4, 4, 28]),
];

#[test]
fn a_two_cycle_trilinear_raw_triangle_blends_the_parallel_rdp_selected_levels() {
    let framebuffer = wgpu_framebuffer(trilinear_words());
    for (row, expected) in EXPECTED_ROWS {
        for x in 4..12 {
            assert_eq!(rgb5(&framebuffer, x, row), expected, "row {row} column {x}");
        }
    }
}

/// `ReferenceBackend` selects LOD from float texel-space derivatives, not
/// paraLLEl's integer `max_d` (fn64/fn64#321). Measured: the two lanes agree
/// on the magnify row (1), the distant row (7) and every uncovered pixel, and
/// differ on every covered pixel of rows 2-6 (60 of 128). This pins the
/// agreeing rows and the size of the filed divergence, so a reference fix
/// fails here and must update this test together with #321.
const REFERENCE_DIVERGENT_ROWS: std::ops::RangeInclusive<u32> = 2..=6;

#[test]
fn the_trilinear_raw_triangle_differential_against_reference_is_bounded_to_issue_321() {
    let words = trilinear_words();
    let wgpu = wgpu_framebuffer(words.clone());
    let reference = reference_framebuffer(&words);
    let mut differing = Vec::new();
    for y in 0..H {
        for x in 0..W {
            if rgb5(&wgpu, x, y) != rgb5(&reference, x, y) {
                differing.push((x, y));
            }
        }
    }
    assert!(
        differing
            .iter()
            .all(|(_, y)| REFERENCE_DIVERGENT_ROWS.contains(y)),
        "the lanes must agree outside the rows #321 names: {differing:?}"
    );
    assert_eq!(
        differing.len(),
        60,
        "measured divergence changed; re-measure and update #321: {differing:?}"
    );
}

fn other_mode_of(stream: &LodStream) -> crate::OtherMode {
    crate::OtherMode::from_wire(stream.other_mode_high, OTHER_MODE_LOW)
}

fn shading_of(stream: &LodStream) -> crate::targets::TexrectShading {
    crate::targets::TexrectShading::new(
        crate::CombineParams::from_wire(stream.combine[0] & 0x00ff_ffff, stream.combine[1]),
        crate::Color4::from_wire(ENV_RGBA),
        crate::PrimColor::from_wire(0, PRIM_RGBA),
    )
}

fn triangle_of(stream: &LodStream) -> crate::raw_dpc::RawTriangle {
    let words = crate::rdp_harness::Tri::flat()
        .left_major()
        .rows(stream.rows.clone())
        .shade([0; 4], [0; 4], [0; 4], [0; 4])
        .texture_planes([0; 4], [0; 4], [0; 4], [0; 4])
        .words();
    crate::raw_dpc::RawTriangle::decode_u32_words(((words[0] >> 24) & 0x3f) as u8, &words).unwrap()
}

fn runs_lod_stage(stream: &LodStream) -> bool {
    crate::targets::triangle_runs_lod_stage(
        other_mode_of(stream),
        &triangle_of(stream),
        shading_of(stream),
    )
}

/// Cycle 0 `(PRIMITIVE - ENVIRONMENT) * LOD_FRACTION + ENVIRONMENT` for colour
/// and alpha (colour slot C 13, alpha slot C 0); cycle 1 passes `COMBINED`.
/// Reads no texel.
const LOD_FRACTION_ONLY_COMBINE: [u32; 2] = set_combine(
    (3 << 20) | (13 << 15) | (3 << 12) | (15 << 5) | 31,
    (5 << 28) | (15 << 24) | (7 << 21) | (7 << 18) | (5 << 15) | (5 << 12) | (5 << 9) | (7 << 3),
);

/// 2-cycle, `G_TL_TILE` (no `tex_lod_en`), perspective, `G_TC_FILT`.
const TWO_CYCLE_NO_TEX_LOD: u32 = TWO_CYCLE | (1 << 19) | (6 << 9) | 0xf0;

/// One-cycle, perspective, `G_TC_FILT`.
const ONE_CYCLE_NO_TEX_LOD: u32 = (1 << 19) | (6 << 9) | 0xf0;

fn one_cycle_combine(color: [u32; 4], alpha: [u32; 4]) -> [u32; 2] {
    let (low, high) = crate::wire_words::combine_wire(color, alpha);
    set_combine(low, high)
}

fn assert_rows(framebuffer: &[u8], rows: &[(u32, [u16; 3])]) {
    for &(row, expected) in rows {
        for x in 4..12 {
            assert_eq!(rgb5(framebuffer, x, row), expected, "row {row} column {x}");
        }
    }
}

#[test]
fn a_two_cycle_lod_fraction_program_without_tex_lod_or_texels_renders_the_fraction() {
    // paraLLEl `rdp_renderer.cpp`: a two-cycle combiner reading LOD_FRACTION
    // sets `uses_lod` without `tex_lod_en`, and `compute_lod_2cycle` writes
    // `lod_frac` whether or not a texel is sampled. No tile is bound at all.
    let stream = LodStream {
        other_mode_high: TWO_CYCLE_NO_TEX_LOD,
        combine: LOD_FRACTION_ONLY_COMBINE,
        bound_tiles: Vec::new(),
        ..LodStream::trilinear()
    };
    assert!(runs_lod_stage(&stream));
    let framebuffer = wgpu_execute(stream.words()).expect("a LOD_FRACTION-only program renders");
    // ENV + (PRIM - ENV) * lod_frac / 256 per channel, PRIM 231, ENV 33:
    // - row 1 magnifies under max level 2: lod_frac 0, so 33.
    // - rows 4 and 6: lod_frac 0x80, so 132.
    // - row 7 is distant (`mip_base` 2 >= 2): lod_frac 0xff, so 230.
    assert_rows(
        &framebuffer,
        &[(1, [4; 3]), (4, [16; 3]), (6, [16; 3]), (7, [28; 3])],
    );
}

#[test]
fn a_stale_tex_lod_on_a_texel_free_program_keeps_its_non_lod_route() {
    // G_CC_SHADE on a textured opcode under a stale G_TL_LOD: paraLLEl would
    // run LOD, but nothing reads it, so the GPU-raster lowering's one LOD
    // gate (`triangle_runs_lod_stage`) must leave the draw where it was.
    let stale = LodStream {
        other_mode_high: ONE_CYCLE_NO_TEX_LOD | TEX_LOD,
        combine: one_cycle_combine([15, 15, 31, 4], [7, 7, 7, 4]),
        ..LodStream::trilinear()
    };
    assert!(!runs_lod_stage(&stale));
    let without_tex_lod = LodStream {
        other_mode_high: ONE_CYCLE_NO_TEX_LOD,
        ..stale.clone()
    };
    assert_eq!(
        wgpu_execute(stale.words()).unwrap(),
        wgpu_execute(without_tex_lod.words()).unwrap()
    );
    // The programs that do observe LOD still take the stage.
    assert!(runs_lod_stage(&LodStream::trilinear()));
    assert!(runs_lod_stage(&LodStream {
        other_mode_high: TWO_CYCLE_NO_TEX_LOD,
        combine: LOD_FRACTION_ONLY_COMBINE,
        ..LodStream::trilinear()
    }));
}

#[test]
fn the_y_neighbour_alone_selects_the_same_levels() {
    // dS/dy carries the step and dS/dx is zero: only `interpolate_stz`'s
    // `stw + (dstzw_dy & ~0x7fff)` neighbour sees it. Ignoring st_dy would
    // magnify every row to level 0.
    let stream = LodStream {
        s_step: SStep::PerScanline,
        ..LodStream::trilinear()
    };
    assert_rows(&wgpu_framebuffer(stream.words()), &EXPECTED_ROWS);
}

#[test]
fn an_undefined_base_tile_reads_power_on_state_only_where_a_pixel_selects_it() {
    // Rows 6 and 7 select tiles 1..=2 only (L1/L2 blend, then distant L2),
    // so an undefined tile 0 is never read and those rows match the draw
    // that binds every tile.
    let lower_rows = LodStream {
        bound_tiles: vec![1, 2, 3],
        rows: 6..8,
        ..LodStream::trilinear()
    };
    assert_rows(
        &wgpu_framebuffer(lower_rows.words()),
        &[(6, [4, 16, 16]), (7, [4, 4, 28])],
    );
    // Row 1 magnifies onto tile 0, which reads as the power-on tile rather
    // than refusing; the rows that never select it are unchanged.
    let all_rows = LodStream {
        bound_tiles: vec![1, 2, 3],
        ..LodStream::trilinear()
    };
    let framebuffer = wgpu_execute(all_rows.words()).expect("tile 0 reads power-on state");
    assert_rows(&framebuffer, &[(6, [4, 16, 16]), (7, [4, 4, 28])]);
}

#[test]
fn the_reserved_texture_detail_encoding_is_refused_by_name() {
    let stream = LodStream {
        other_mode_high: OTHER_MODE_HIGH | DETAIL_SHARPEN | DETAIL_DETAIL,
        ..LodStream::trilinear()
    };
    let error = wgpu_execute(stream.words()).expect_err("encoding 3 is reserved");
    let expected = crate::targets::TexrectExecutionError::ReservedTextureDetail.to_string();
    assert!(
        error.contains(&expected),
        "expected {expected:?}, got {error}"
    );
}

#[test]
fn a_one_cycle_lod_fraction_read_without_tex_lod_is_refused_by_name() {
    // `combiner_uses_lod_frac` is false in one-cycle mode, so without
    // `tex_lod_en` paraLLEl computes no `lod_frac` for the combiner to read.
    for combine in [
        // (TEXEL0 - 0) * LOD_FRACTION + 0: a texel source is bound.
        one_cycle_combine([1, 15, 13, 7], [7, 7, 7, 1]),
        // (PRIMITIVE - ENVIRONMENT) * LOD_FRACTION + ENVIRONMENT: no texel.
        one_cycle_combine([3, 5, 13, 5], [7, 7, 7, 3]),
    ] {
        let stream = LodStream {
            other_mode_high: ONE_CYCLE_NO_TEX_LOD,
            combine,
            ..LodStream::trilinear()
        };
        let error = wgpu_execute(stream.words()).expect_err("one-cycle LOD_FRACTION is refused");
        assert!(
            error.contains("triangle combiner admission evaluates only")
                && error.contains("selects LodFraction"),
            "expected the triangle-named LodFraction refusal, got {error}"
        );
    }
}

#[test]
fn sharpen_extrapolates_only_the_magnified_rows() {
    let stream = LodStream {
        other_mode_high: OTHER_MODE_HIGH | DETAIL_SHARPEN,
        ..LodStream::trilinear()
    };
    let framebuffer = wgpu_framebuffer(stream.words());
    // Rows 4, 6 and 7 are not magnified, so sharpen leaves them as clamp
    // draws them (row 7 is distant: tile0 = tile1 = level 2).
    assert_rows(&framebuffer, &EXPECTED_ROWS[1..]);
    // Row 1 magnifies: lod_frac = (max_d << 3) - 0x100 < 0 between levels 0
    // and 1, so green extrapolates below level 0's 33.
    for x in 4..12 {
        let [_, green, blue] = rgb5(&framebuffer, x, 1);
        assert!(green < 4, "column {x}: sharpened green {green}");
        assert_eq!(blue, 4, "column {x}");
    }
}

#[test]
fn detail_shifts_the_selected_pair_up_one_level() {
    let stream = LodStream {
        other_mode_high: OTHER_MODE_HIGH | DETAIL_DETAIL,
        ..LodStream::trilinear()
    };
    // Detail, from `compute_lod_2cycle`:
    // - row 4: max_d 48, mip_base 0, lod_frac 0x80; tile0 1, tile1 2.
    // - row 6: max_d 96, mip_base 1, lod_frac 0x80; tile0 2, tile1 3.
    // - row 7: distant (mip_base 2 >= 2), and detail keeps lod_frac
    //   ((192 << 3) >> 2) & 0xff = 0x80; tile0 = tile1 = 2 + 1 = level 3.
    assert_rows(
        &wgpu_framebuffer(stream.words()),
        &[(4, [4, 16, 16]), (6, [16, 16, 16]), (7, [28, 28, 4])],
    );
}

#[test]
fn untextured_two_cycle_triangle_reading_lod_fraction_evaluates_zero_derivative_lod() {
    // 1. Alpha-C LOD_FRACTION on an untextured 2-cycle triangle (e.g.
    //    cycle 0 = PRIMITIVE, cycle 1 = (COMBINED - COMBINED) * LOD_FRACTION + COMBINED).
    let mut words = Vec::new();
    words.extend([word(0x2f, TWO_CYCLE_NO_TEX_LOD), OTHER_MODE_LOW]);
    words.extend(set_color_image_rgba16());
    words.extend([word(0x2d, 0), ((W << 2) << 12) | (H << 2)]);
    words.extend(set_prim_color(0, 0, PRIM_RGBA));
    words.extend([word(SET_ENV_COLOR, 0), ENV_RGBA]);
    words.extend(set_combine(0xfcf7_fe00, 0xf001_f600));
    words.extend(
        crate::rdp_harness::Tri::flat()
            .left_major()
            .edges(4.0, 12.0)
            .rows(1..4)
            .words(),
    );
    let fb = wgpu_execute(words).expect("untextured 2-cycle alpha-C LOD_FRACTION must execute");
    assert_rows(&fb, &[(1, [28; 3]), (2, [28; 3]), (3, [28; 3])]);

    // 2. Observable color-C LOD_FRACTION on an untextured 2-cycle triangle:
    //    S=T=W=0 -> max_d=0. With max_level=0 (default on flat tri) and Clamp detail,
    //    compute_lod returns distant=true -> lod_frac = 0xff (255/256), so
    //    ENV(33) + (PRIM(231) - ENV(33)) * 255/256 = 230 -> 5-bit 28.
    let mut obs_words = Vec::new();
    obs_words.extend([word(0x2f, TWO_CYCLE_NO_TEX_LOD), OTHER_MODE_LOW]);
    obs_words.extend(set_color_image_rgba16());
    obs_words.extend([word(0x2d, 0), ((W << 2) << 12) | (H << 2)]);
    obs_words.extend(set_prim_color(0, 0, PRIM_RGBA));
    obs_words.extend([word(SET_ENV_COLOR, 0), ENV_RGBA]);
    obs_words.extend(LOD_FRACTION_ONLY_COMBINE);
    obs_words.extend(
        crate::rdp_harness::Tri::flat()
            .left_major()
            .edges(4.0, 12.0)
            .rows(1..4)
            .words(),
    );
    let obs_fb = wgpu_execute(obs_words)
        .expect("untextured 2-cycle color-C LOD_FRACTION must execute");
    assert_rows(&obs_fb, &[(1, [28; 3]), (2, [28; 3]), (3, [28; 3])]);

    // 3. One-cycle textured triangle with `tex_lod = false` and dead alpha-C
    //    `(COMBINED - COMBINED) * LOD_FRACTION + COMBINED` (wire 0xfc00_0000 / 0x0000_8040):
    //    slot C multiplies an exact zero (`A == B`), so no LOD stage is required.
    let dead_one_cycle = LodStream {
        other_mode_high: ONE_CYCLE_NO_TEX_LOD,
        combine: set_combine(0xfc00_0000, 0x0000_8040),
        ..LodStream::trilinear()
    };
    assert!(!runs_lod_stage(&dead_one_cycle));
    let dead_fb = wgpu_execute(dead_one_cycle.words())
        .expect("one-cycle dead (A == B) LOD_FRACTION multiplier must execute");
    assert_rows(&dead_fb, &[(1, LEVEL_RGB[0]), (4, LEVEL_RGB[0])]);
}
