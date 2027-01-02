//! End-to-end evidence for the host-resolution replay: guest packets go
//! through planning, execution and publication, a VI field is presented, and
//! the high-resolution image that field receives is checked against geometry
//! worked out from the packet's own coefficients.

use super::*;
use std::time::Duration;
use crate::{PresentationGeometryScale, PresentationMsaa};
use fn64_render::{
    PresentRequest, PresentedPostViFieldAvailability, ViPresentation, ViScanoutRegisters,
    ViScanoutState,
};

const Z_ADDRESS: u32 = 0x3000;
const RED: u32 = 0xff00_00ff;
const GREEN: u32 = 0x00ff_00ff;
const BLUE: u32 = 0x0000_ffff;
const ONE_CYCLE: u32 = 0;
const TWO_CYCLE: u32 = 1;
const Z_COMPARE_UPDATE: u32 = 0x30;
/// `FORCE_BL` with `IN * IN_A + MEM * (1 - IN_A)` in both cycles.
const TRANSLUCENT: u32 = 0x0050_4240;

struct Guest {
    backend: WgpuBackend,
    session: RawDpcAbiSession,
    /// Logical-order guest memory.
    memory: Vec<u8>,
}

impl Guest {
    fn new(scale: PresentationGeometryScale) -> Self {
        let (mut backend, session) = WgpuBackend::try_new().unwrap();
        configure_fill_target_height(&mut backend);
        backend.enable_presented_post_vi_field_delivery().unwrap();
        let control = backend.presentation_geometry_control();
        control.set_msaa(PresentationMsaa::Off);
        control.set_scale(Some(scale));
        Self {
            backend,
            session,
            memory: vec![0; LAYOUT_BYTES as usize],
        }
    }

    fn submit(&mut self, words: Vec<u32>) {
        let planned = self
            .backend
            .plan_raw_dpc(self.session.plan_request(capture(words)))
            .unwrap();
        let reads = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let start = read.range().start().get() as usize;
                    let end = start + read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, self.memory[start..end].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound = self.session.finalize_and_submit(planned, reads).unwrap();
        let submission = bound.submission();
        let prepared = self.backend.execute_raw_dpc(bound).unwrap();
        let writes = self.backend.staged_guest_render_target_writes(submission);
        let committed = self
            .session
            .commit_guest_render_target_writes(prepared, writes.clone())
            .unwrap();
        let payloads = self.backend.committed_guest_render_target_bytes(submission);
        for (write, bytes) in writes.iter().zip(&payloads) {
            let ResourceRegion::Rdram { range, .. } = write.access().region() else {
                panic!("a render target lives in RDRAM");
            };
            let start = range.start().get() as usize;
            self.memory[start..start + bytes.len()].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        self.backend
            .publish_raw_dpc(self.session.seal_publication(committed, ready).unwrap());
    }

    fn present(&mut self) -> Image {
        let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        fn64_runtime::RdramViewMut::from_storage(&mut storage)
            .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), &self.memory);
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 0x0202;
        words[1] = FILL_TARGET_ADDRESS;
        words[2] = FILL_TARGET_WIDTH;
        words[9] = FILL_TARGET_WIDTH;
        words[10] = FILL_TARGET_HEIGHT * 2;
        words[12] = 1024;
        words[13] = 1024;
        self.backend
            .present(PresentRequest::live(
                ViPresentation {
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                    ..Default::default()
                },
                fn64_runtime::PhysicalRdramRead::from_storage(&storage),
            ))
            .unwrap();
        let PresentedPostViFieldAvailability::Ready(native) =
            self.backend.take_presented_post_vi_field()
        else {
            panic!("the native field is always delivered");
        };
        let field = self
            .backend
            .presentation_geometry_control()
            .wait_for_field(
                &native,
                self.backend.diagnostic_wait_timeout(Duration::from_secs(10)),
            )
            .unwrap();
        let high = field.presentation_geometry().expect("a replayed field");
        Image {
            width: high.width(),
            height: high.height(),
            rgba: high.rgba8().to_vec(),
        }
    }
}

struct Image {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Image {
    fn at(&self, x: u32, y: u32) -> [u8; 3] {
        let start = ((y * self.width + x) * 4) as usize;
        self.rgba[start..start + 3].try_into().unwrap()
    }
}

fn color_target() -> [u32; 2] {
    set_color_image_rgba16()
}

fn clear(address: u32, halfword: u32) -> Vec<u32> {
    [
        [
            word(SET_COLOR_IMAGE, (2 << 19) | (FILL_TARGET_WIDTH - 1)),
            address,
        ],
        fill_cycle_other_mode(0),
        set_fill_color(halfword << 16 | halfword),
        fill_rectangle(0, 0, FILL_TARGET_WIDTH - 1, FILL_TARGET_HEIGHT - 1),
    ]
    .concat()
}

fn solid(cycle: u32, low: u32, color: u32) -> Vec<u32> {
    let mut words = [
        [word(0x3e, 0), Z_ADDRESS],
        color_target(),
        set_other_mode(cycle, low),
        // PRIMITIVE, color and alpha, in both combiner cycles.
        [word(0x3c, 0x00ff_ffff), 0xfffd_f6db],
    ]
    .concat();
    words.extend(set_prim_color(0, 0, color));
    words
}

/// Columns `0..right` of every row, with depth `z + dzdx * x + dzdy * y`: the
/// two triangles either side of the diagonal from upper right to lower left.
fn deep_box(right: i32, z: i32, dzdx: i32, dzdy: i32) -> Vec<u32> {
    let bottom = crate::wire_words::line(FILL_TARGET_HEIGHT as i16);
    let diagonal = -(right << 16) / FILL_TARGET_HEIGHT as i32;
    // The first has a flat top, so its middle vertex is at the first row and
    // the diagonal is its lower edge.
    [(true, 0, 0), (false, right, bottom)]
        .into_iter()
        .flat_map(|(left_major, major, ym)| {
            let edges = crate::wire_words::EdgeWords {
                lft: left_major,
                yl: bottom,
                ym,
                yh: 0,
                xh: crate::wire_words::px(major),
                xm: crate::wire_words::px(right),
                dxmdy: diagonal,
                xl: crate::wire_words::px(right - major),
                dxldy: diagonal,
                ..crate::wire_words::EdgeWords::zeroed()
            };
            let mut words = edges.words(0, 0x09).to_vec();
            words.extend([z + dzdx * major, dzdx, dzdy, dzdy].map(|value| (value << 16) as u32));
            words
        })
        .collect()
}

fn whole_rectangle() -> [u32; 2] {
    fill_rectangle(0, 0, FILL_TARGET_WIDTH, FILL_TARGET_HEIGHT)
}

fn occluded_scene(scale: PresentationGeometryScale, cycle: u32) -> Image {
    let mut guest = Guest::new(scale);
    // Four packets: the replay carries depth from one into the next.
    guest.submit([clear(Z_ADDRESS, 0xfffc), clear(FILL_TARGET_ADDRESS, 1)].concat());
    let width = FILL_TARGET_WIDTH as i32;
    guest.submit(
        [
            solid(cycle, Z_COMPARE_UPDATE, GREEN),
            deep_box(width, 0x4000, 0, 0),
        ]
        .concat(),
    );
    // 0x2000 + 0x400 x - 0x200 y is nearer than 0x4000 left of x = 8 + y / 2.
    guest.submit(
        [
            solid(cycle, Z_COMPARE_UPDATE, RED),
            deep_box(width, 0x2000, 0x400, -0x200),
        ]
        .concat(),
    );
    guest.submit(
        [
            solid(cycle, Z_COMPARE_UPDATE, BLUE),
            deep_box(width, 0x7000, 0, 0),
        ]
        .concat(),
    );
    guest.present()
}

#[test]
fn depth_buffered_surfaces_intersect_at_host_resolution() {
    for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
        for cycle in [ONE_CYCLE, TWO_CYCLE] {
            let image = occluded_scene(scale, cycle);
            let s = scale.factor();
            assert_eq!(
                (image.width, image.height),
                (FILL_TARGET_WIDTH * s, FILL_TARGET_HEIGHT * s)
            );
            let mut crossings = std::collections::BTreeSet::new();
            for y in 0..image.height {
                let row: Vec<_> = (0..image.width).map(|x| image.at(x, y)).collect();
                let crossing = row.iter().take_while(|rgb| rgb[0] > 240).count() as u32;
                for (x, rgb) in row.iter().enumerate() {
                    let (red, green) = if (x as u32) < crossing {
                        (255, 0)
                    } else {
                        (0, 255)
                    };
                    assert_eq!(*rgb, [red, green, 0], "{s}x cycle {cycle} at ({x},{y})");
                }
                let expected = 8.0 * s as f32 + (y as f32 + 0.5) / 2.0;
                assert!(
                    (crossing as f32 - expected).abs() <= 1.0,
                    "{s}x row {y}: surfaces cross at {crossing}, expected {expected}"
                );
                crossings.insert(crossing);
            }
            // The guest raster can hold at most one crossing per guest row.
            assert!(
                crossings.len() as u32 >= image.height / 2,
                "{s}x: {} distinct crossings",
                crossings.len()
            );
        }
    }
}

#[test]
fn depth_occlusion_ignores_submission_order() {
    for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
        let mut guest = Guest::new(scale);
        guest.submit(
            [
                clear(Z_ADDRESS, 0xfffc),
                clear(FILL_TARGET_ADDRESS, 1),
                solid(ONE_CYCLE, Z_COMPARE_UPDATE, RED),
                deep_box(6, 0x1000, 0, 0),
                solid(ONE_CYCLE, Z_COMPARE_UPDATE, GREEN),
                deep_box(12, 0x4000, 0, 0),
            ]
            .concat(),
        );
        let image = guest.present();
        let s = scale.factor();
        for y in 0..image.height {
            for x in 0..image.width {
                let expected = match x / s {
                    0..=5 => [255, 0, 0],
                    6..=11 => [0, 255, 0],
                    _ => [0, 0, 0],
                };
                assert_eq!(image.at(x, y), expected, "{s}x at ({x},{y})");
            }
        }
    }
}

/// A frame draws its background before it first uses the depth buffer. The
/// replay must keep that background when the depth clear shows it a new scene,
/// or each translucent layer lands on the preceding frame's.
#[test]
fn a_new_scene_keeps_the_background_drawn_before_its_depth_clear() {
    let mut guest = Guest::new(PresentationGeometryScale::X2);
    guest.submit(clear(FILL_TARGET_ADDRESS, 1));
    let mut frames = Vec::new();
    for _ in 0..4 {
        guest.submit(
            [
                solid(ONE_CYCLE, 0, BLUE),
                whole_rectangle().to_vec(),
                clear(Z_ADDRESS, 0xfffc),
                solid(ONE_CYCLE, Z_COMPARE_UPDATE, GREEN),
                deep_box(4, 0x4000, 0, 0),
                solid(ONE_CYCLE, TRANSLUCENT, 0xffff_ff80),
                whole_rectangle().to_vec(),
            ]
            .concat(),
        );
        frames.push(guest.present());
    }
    // Five-bit A is 16 of 31, so white covers 132 of 255.
    let background = frames[0].at(24, 8);
    assert!(
        background[0].abs_diff(132) <= 1 && background[2] == 255,
        "{background:?}"
    );
    for frame in &frames[1..] {
        assert_eq!(frame.rgba, frames[0].rgba);
    }
}

#[test]
fn pixels_the_guest_cpu_painted_stay_behind_replayed_draws() {
    let mut guest = Guest::new(PresentationGeometryScale::X2);
    let target = FILL_TARGET_ADDRESS as usize
        ..(FILL_TARGET_ADDRESS + FILL_TARGET_WIDTH * FILL_TARGET_HEIGHT * 2) as usize;
    for pixel in guest.memory[target].chunks_exact_mut(2) {
        pixel.copy_from_slice(&0x07c1u16.to_be_bytes());
    }
    guest.submit(
        [
            clear(Z_ADDRESS, 0xfffc),
            solid(ONE_CYCLE, Z_COMPARE_UPDATE, RED),
            deep_box(4, 0x4000, 0, 0),
        ]
        .concat(),
    );
    let image = guest.present();
    assert_eq!(image.at(2, 8), [255, 0, 0]);
    let [red, green, blue] = image.at(20, 8);
    assert!(red == 0 && green >= 248 && blue == 0);
}

#[test]
fn partial_cpu_hud_overlay_holds_2x_and_4x_and_full_overwrite_fails_closed() {
    for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
        for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
            let mut guest = Guest::new(scale);
            guest.backend.presentation_geometry_control().set_msaa(msaa);
            guest.submit(
                [
                    clear(Z_ADDRESS, 0xfffc),
                    clear(FILL_TARGET_ADDRESS, 1),
                    solid(ONE_CYCLE, Z_COMPARE_UPDATE, RED),
                    deep_box(8, 0x2000, 0, 0),
                ]
                .concat(),
            );
            // Guest CPU writes a small bright-cyan HUD badge directly into RDRAM
            // at guest pixels (x=1..3, y=1..3) = 4 of 512 pixels (< 1%).
            let cyan_rgba5551 = 0x07ffu16.to_be_bytes();
            for y in 1..3u32 {
                for x in 1..3u32 {
                    let off = (FILL_TARGET_ADDRESS + (y * FILL_TARGET_WIDTH + x) * 2) as usize;
                    guest.memory[off..off + 2].copy_from_slice(&cyan_rgba5551);
                }
            }
            let image = guest.present();
            let s = scale.factor();
            // CPU-written HUD pixel displays the live native cyan (never stale red).
            let hud = image.at(1 * s, 1 * s);
            assert!(
                hud[0] == 0 && hud[1] >= 248 && hud[2] >= 248,
                "{scale:?}/{msaa:?} HUD pixel was stale: {hud:?}"
            );
            // Untouched 3D triangle pixel stays red and upscaled.
            assert_eq!(image.at(5 * s, 5 * s), [255, 0, 0]);

            // Now overwrite > 50% of guest framebuffer from CPU -> must fail closed
            // with GuestFramebufferChanged and record granular diagnostic.
            for y in 0..FILL_TARGET_HEIGHT {
                for x in 0..FILL_TARGET_WIDTH {
                    let off = (FILL_TARGET_ADDRESS + (y * FILL_TARGET_WIDTH + x) * 2) as usize;
                    guest.memory[off..off + 2].copy_from_slice(&cyan_rgba5551);
                }
            }
            let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
            fn64_runtime::RdramViewMut::from_storage(&mut storage)
                .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), &guest.memory);
            let mut words = [0; ViScanoutRegisters::WORD_COUNT];
            words[0] = 0x0202;
            words[1] = FILL_TARGET_ADDRESS;
            words[2] = FILL_TARGET_WIDTH;
            words[9] = FILL_TARGET_WIDTH;
            words[10] = FILL_TARGET_HEIGHT * 2;
            words[12] = 1024;
            words[13] = 1024;
            guest
                .backend
                .present(PresentRequest::live(
                    ViPresentation {
                        scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                        ..Default::default()
                    },
                    fn64_runtime::PhysicalRdramRead::from_storage(&storage),
                ))
                .unwrap();
            let PresentedPostViFieldAvailability::Ready(native) =
                guest.backend.take_presented_post_vi_field()
            else {
                panic!("native field delivered");
            };
            assert_eq!(
                native.presentation_geometry().err(),
                Some(fn64_render::PresentationGeometryUnavailable::GuestFramebufferChanged)
            );
            assert!(matches!(
                guest
                    .backend
                    .presentation_geometry_control()
                    .last_fallback_diagnostic(),
                Some(crate::PresentationFallbackDiagnostic::GuestFramebufferOverwritten { .. })
            ));
        }
    }
}

/// Regression test for `#1143`: a host replay with `LOD_TILES` that samples an
/// unbound mip tile must check TMEM status synchronously on frame N and refuse
/// frame N before publication or `CachedRaster` caching, rather than publishing
/// an opaque-black raster and misattributing the refusal to frame N+1.
#[test]
fn lod_tiles_unbound_mip_refuses_frame_n_synchronously_without_publishing_black() {
    const TEX_ADDR: u32 = 0x2000;
    const OTHER_MODE_TEXTURE_LOD: u32 = 1 << 16;
    // SetCombine 1-cycle: output TEXEL0 directly.
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];

    let mut guest = Guest::new(PresentationGeometryScale::X2);
    // Populate an 8x8 RGBA16 green texture at TEX_ADDR.
    for texel in 0..(8 * 8usize) {
        let off = TEX_ADDR as usize + texel * 2;
        guest.memory[off..off + 2].copy_from_slice(&0x07c1u16.to_be_bytes());
    }

    let present_raw = |guest: &mut Guest, tick: u64| {
        let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        fn64_runtime::RdramViewMut::from_storage(&mut storage)
            .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), &guest.memory);
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 0x0202;
        words[1] = FILL_TARGET_ADDRESS;
        words[2] = FILL_TARGET_WIDTH;
        words[9] = FILL_TARGET_WIDTH;
        words[10] = FILL_TARGET_HEIGHT * 2;
        words[12] = 1024;
        words[13] = 1024;
        guest
            .backend
            .present(PresentRequest::live(
                ViPresentation {
                    noise_seed: tick,
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                    ..Default::default()
                },
                fn64_runtime::PhysicalRdramRead::from_storage(&storage),
            ))
            .unwrap();
        let PresentedPostViFieldAvailability::Ready(native) =
            guest.backend.take_presented_post_vi_field()
        else {
            panic!("native field delivered");
        };
        guest
            .backend
            .presentation_geometry_control()
            .wait_for_field(
                &native,
                guest.backend.diagnostic_wait_timeout(Duration::from_secs(10)),
            )
            .unwrap()
    };

    // Frame 1: clean valid red scene (no LOD_TILES) -> succeeds at 2x.
    guest.submit(
        [
            clear(Z_ADDRESS, 0xfffc),
            clear(FILL_TARGET_ADDRESS, 1),
            solid(ONE_CYCLE, Z_COMPARE_UPDATE, RED),
            deep_box(FILL_TARGET_WIDTH as i32, 0x2000, 0, 0),
        ]
        .concat(),
    );
    let f1 = present_raw(&mut guest, 1);
    let f1_geo = f1.presentation_geometry().expect("frame 1 succeeds at 2x");
    assert_eq!(&f1_geo.rgba8()[0..3], &[255, 0, 0]);

    // Frame 2: LOD_TILES enabled with base tile 0 bound and max_level = 1,
    // tile 1 intentionally UNBOUND, and steep UV slope (8 texels/guest-px ->
    // 4 texels/host-px at 2x -> footprint 4.0 -> selects unbound tile 1).
    let mut lod_words = Vec::new();
    lod_words.extend(clear(FILL_TARGET_ADDRESS, 1));
    lod_words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
    lod_words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
    lod_words.extend(load_sync());
    lod_words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
    // Bind ONLY tile 0 (tile 1 remains unbound).
    lod_words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), (3 << 14) | (3 << 4)]);
    lod_words.extend(set_tile_size_words(0, 7 * 4, 7 * 4));
    lod_words.extend(color_target());
    lod_words.extend(crate::wire_words::set_other_mode_bits(
        ONE_CYCLE,
        OTHER_MODE_TEXTURE_LOD,
        0,
    ));
    lod_words.extend(COMBINE_TEXEL0);
    let bot = crate::wire_words::line(FILL_TARGET_HEIGHT as i16);
    let tri = crate::wire_words::EdgeWords {
        lft: true,
        level: 1,
        tile: 0,
        yl: bot,
        ym: 0,
        yh: 0,
        xh: crate::wire_words::px(0),
        dxhdy: 0,
        xm: crate::wire_words::px(FILL_TARGET_WIDTH as i32),
        dxmdy: 0,
        xl: crate::wire_words::px(FILL_TARGET_WIDTH as i32),
        dxldy: -((FILL_TARGET_WIDTH as i32) << 16) / FILL_TARGET_HEIGHT as i32,
    };
    // Opcode 0x0a = textured triangle (non-perspective: dsdx = 256 S10.5/px = 8 texels/px).
    lod_words.extend(tri.words(0, 0x0a));
    lod_words.extend(crate::wire_words::coefficient_halves(
        [0, 0, 0, 0],
        [256 << 16, 0, 0, 0],
        [0, 256 << 16, 0, 0],
        [0, 256 << 16, 0, 0],
    ));
    guest.submit(lod_words);

    // Frame 2 MUST refuse synchronously with GpuRenderFailed (never publish black).
    let f2 = present_raw(&mut guest, 2);
    assert_eq!(
        f2.presentation_geometry().err(),
        Some(fn64_render::PresentationGeometryUnavailable::GpuRenderFailed),
        "frame 2 LOD_TILES unbound mip must refuse synchronously, not publish black"
    );

    // Re-presenting static Frame 2 MUST still refuse (never cached as CachedRaster).
    let f2_repeat = present_raw(&mut guest, 3);
    assert_eq!(
        f2_repeat.presentation_geometry().err(),
        Some(fn64_render::PresentationGeometryUnavailable::GpuRenderFailed),
        "static repeat of failed LOD_TILES frame must not reuse a cached failure"
    );

    // Frame 3: clean green scene (no LOD_TILES) MUST succeed immediately (no
    // misattributed deferred failure from frame 2).
    guest.submit(
        [
            clear(Z_ADDRESS, 0xfffc),
            clear(FILL_TARGET_ADDRESS, 1),
            solid(ONE_CYCLE, Z_COMPARE_UPDATE, GREEN),
            deep_box(FILL_TARGET_WIDTH as i32, 0x2000, 0, 0),
        ]
        .concat(),
    );
    let f3 = present_raw(&mut guest, 4);
    let f3_geo = f3
        .presentation_geometry()
        .expect("frame 3 must succeed without inheriting frame 2's LOD failure");
    assert_eq!(&f3_geo.rgba8()[0..3], &[0, 255, 0]);
    crate::PresentationGeometryControl::trace_flush();
}

/// Regression test for `#1450`: a mipmapped (`LOD_TILES`) scene where all
/// reachable mip tiles are bound renders cleanly at 4x MSAA with batched
/// identical-state triangles through the single-target `fs_host_color_only`
/// pipeline without forcing a synchronous status readback.
#[test]
fn bound_lod_tiles_and_batched_triangles_render_cleanly_at_4x_msaa() {
    const TEX_ADDR: u32 = 0x2000;
    const OTHER_MODE_TEXTURE_LOD: u32 = 1 << 16;
    // SetCombine 1-cycle: output TEXEL0 directly.
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];

    let mut guest = Guest::new(PresentationGeometryScale::X4);
    let control = guest.backend.presentation_geometry_control();
    control.set_msaa(crate::PresentationMsaa::X4);
    control.set_sprite_filter(crate::PresentationSpriteFilter::EdgeSmooth);

    // Populate an 8x8 RGBA16 solid green texture in guest RDRAM.
    for texel in 0..(8 * 8usize) {
        let off = TEX_ADDR as usize + texel * 2;
        guest.memory[off..off + 2].copy_from_slice(&0x07c1u16.to_be_bytes());
    }

    let present_raw = |guest: &mut Guest, tick: u64| {
        let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        fn64_runtime::RdramViewMut::from_storage(&mut storage)
            .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), &guest.memory);
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 0x0202;
        words[1] = FILL_TARGET_ADDRESS;
        words[2] = FILL_TARGET_WIDTH;
        words[9] = FILL_TARGET_WIDTH;
        words[10] = FILL_TARGET_HEIGHT * 2;
        words[12] = 1024;
        words[13] = 1024;
        guest
            .backend
            .present(PresentRequest::live(
                ViPresentation {
                    noise_seed: tick,
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                    ..Default::default()
                },
                fn64_runtime::PhysicalRdramRead::from_storage(&storage),
            ))
            .unwrap();
        let PresentedPostViFieldAvailability::Ready(native) =
            guest.backend.take_presented_post_vi_field()
        else {
            panic!("native field delivered");
        };
        guest
            .backend
            .presentation_geometry_control()
            .wait_for_field(
                &native,
                guest.backend.diagnostic_wait_timeout(Duration::from_secs(10)),
            )
            .unwrap()
    };

    let mut words = Vec::new();
    words.extend(clear(FILL_TARGET_ADDRESS, 1));
    words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
    words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
    words.extend(load_sync());
    words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
    // Bind BOTH tile 0 and tile 1 (all reachable mip tiles for base=0, level=1).
    for tile in 0..=1u32 {
        words.extend([
            word(SET_TILE, (2 << 19) | (2 << 9)),
            (tile << 24) | (3 << 14) | (3 << 4),
        ]);
        words.extend(set_tile_size_words(tile, 7 * 4, 7 * 4));
    }
    words.extend(color_target());
    words.extend(crate::wire_words::set_other_mode_bits(
        ONE_CYCLE,
        OTHER_MODE_TEXTURE_LOD,
        0,
    ));
    words.extend(COMBINE_TEXEL0);
    // Emit two consecutive identical-state textured triangles covering the full
    // target so both state-batching and bound-LOD single-target rendering run.
    let bot = crate::wire_words::line(FILL_TARGET_HEIGHT as i16);
    let upper = crate::wire_words::EdgeWords {
        lft: true,
        level: 1,
        tile: 0,
        yl: bot,
        ym: 0,
        yh: 0,
        xh: crate::wire_words::px(0),
        dxhdy: 0,
        xm: crate::wire_words::px(FILL_TARGET_WIDTH as i32),
        dxmdy: 0,
        xl: crate::wire_words::px(FILL_TARGET_WIDTH as i32),
        dxldy: -((FILL_TARGET_WIDTH as i32) << 16) / FILL_TARGET_HEIGHT as i32,
    };
    let lower = crate::wire_words::EdgeWords {
        lft: false,
        level: 1,
        tile: 0,
        yl: bot,
        ym: 0,
        yh: 0,
        xh: crate::wire_words::px(FILL_TARGET_WIDTH as i32),
        dxhdy: 0,
        xm: crate::wire_words::px(0),
        dxmdy: 0,
        xl: crate::wire_words::px(0),
        dxldy: ((FILL_TARGET_WIDTH as i32) << 16) / FILL_TARGET_HEIGHT as i32,
    };
    for tri in [upper, lower] {
        words.extend(tri.words(0, 0x0a));
        words.extend(crate::wire_words::coefficient_halves(
            [0, 0, 0, 0],
            [256 << 16, 0, 0, 0],
            [0, 256 << 16, 0, 0],
            [0, 256 << 16, 0, 0],
        ));
    }
    guest.submit(words);

    let field = present_raw(&mut guest, 1);
    let geo = field
        .presentation_geometry()
        .expect("bound LOD_TILES batched triangles must succeed at 4x MSAA");
    assert_eq!(geo.scale(), 4);
    let rgba = geo.rgba8();
    assert_eq!(&rgba[0..3], &[0, 255, 0], "top-left triangle must render green");
    let lower_x = (geo.width() - 4) as usize;
    let lower_y = (geo.height() - 4) as usize;
    let lower_px = (lower_y * geo.width() as usize + lower_x) * 4;
    assert_eq!(
        &rgba[lower_px..lower_px + 3],
        &[0, 255, 0],
        "bottom-right batched triangle interior must render green"
    );
}

/// Regression test for `#1450` R1 blocker B2: `sprite_edge` must NOT skip
/// corner beveling when `ramp = length(fwidth(texel)) >= 1.0` on a magnified
/// triangle quad (e.g. host derivatives `(0.75, 0)` and `(0, 0.75)`, where
/// `ramp = 1.06066 >= 1.0`).
#[test]
fn sprite_edge_bevels_magnified_triangle_quad_when_ramp_exceeds_one() {
    const TEX_ADDR: u32 = 0x2000;
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];
    const WHITE_5551: u16 = 0xffff;
    const BLACK_5551: u16 = 0x0001;

    let render = |filter: crate::PresentationSpriteFilter| -> Image {
        let (w, h) = (16u32, 16u32);
        let mut guest = CustomGuest::new(w, h, PresentationGeometryScale::X2);
        guest
            .backend
            .presentation_geometry_control()
            .set_sprite_filter(filter);

        // 8x8 RGBA16 diagonal staircase: white where x + y < 8, black otherwise.
        for ty in 0..8usize {
            for tx in 0..8usize {
                let off = TEX_ADDR as usize + (ty * 8 + tx) * 2;
                let texel = if tx + ty < 8 { WHITE_5551 } else { BLACK_5551 };
                guest.memory[off..off + 2].copy_from_slice(&texel.to_be_bytes());
            }
        }

        let mut words = Vec::new();
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
        words.extend(fill_cycle_other_mode(0));
        words.extend(set_fill_color(0x0001_0001));
        words.extend(fill_rectangle(0, 0, w - 1, h - 1));
        words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
        words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
        words.extend(load_sync());
        words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
        words.extend([
            word(SET_TILE, (2 << 19) | (2 << 9)),
            (3 << 14) | (3 << 4),
        ]);
        words.extend(set_tile_size_words(0, 7 * 4, 7 * 4));
        words.extend(crate::wire_words::set_other_mode_bits(ONE_CYCLE, 0, 0));
        words.extend(COMBINE_TEXEL0);

        // Full 16x16 non-perspective triangle quad with dsdx = dtdy = 48 S10.5/guest-px
        // (1.5 texels/guest-px -> 0.75 texels/host-px at 2x -> ramp = sqrt(2)*0.75 = 1.06066).
        let bot = crate::wire_words::line(h as i16);
        let upper = crate::wire_words::EdgeWords {
            lft: true,
            yl: bot,
            ym: 0,
            yh: 0,
            xh: crate::wire_words::px(0),
            dxhdy: 0,
            xm: crate::wire_words::px(w as i32),
            dxmdy: 0,
            xl: crate::wire_words::px(w as i32),
            dxldy: -((w as i32) << 16) / h as i32,
            ..crate::wire_words::EdgeWords::zeroed()
        };
        let lower = crate::wire_words::EdgeWords {
            lft: false,
            yl: bot,
            ym: 0,
            yh: 0,
            xh: crate::wire_words::px(w as i32),
            dxhdy: 0,
            xm: crate::wire_words::px(0),
            dxmdy: 0,
            xl: crate::wire_words::px(0),
            dxldy: ((w as i32) << 16) / h as i32,
            ..crate::wire_words::EdgeWords::zeroed()
        };
        let step = 48 << 16;
        for tri in [upper, lower] {
            let s0 = if tri.lft { 0 } else { (w as i32) * step };
            words.extend(tri.words(0, 0x0a));
            words.extend(crate::wire_words::coefficient_halves(
                [s0, 0, 0, 0],
                [step, 0, 0, 0],
                [0, step, 0, 0],
                [0, step, 0, 0],
            ));
        }
        guest.submit(words);
        guest.present().1
    };

    let off = render(crate::PresentationSpriteFilter::Off);
    let edge = render(crate::PresentationSpriteFilter::EdgeSmooth);
    assert_eq!((off.width, off.height), (32, 32));
    assert_eq!((edge.width, edge.height), (32, 32));

    let off_beveled = (0..off.height)
        .flat_map(|y| (0..off.width).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let r = off.at(x, y)[0];
            r > 0 && r < 255
        })
        .count();
    assert_eq!(
        off_beveled, 0,
        "point-sampled unfiltered diagonal must contain only 0 or 255 pixels"
    );

    let edge_beveled = (0..edge.height)
        .flat_map(|y| (0..edge.width).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let r = edge.at(x, y)[0];
            r > 0 && r < 255
        })
        .count();
    assert!(
        edge_beveled > 0,
        "EdgeSmooth must bevel magnified diagonal triangle quads even when ramp >= 1.0"
    );
}

/// Regression test for `#1450` R1 blocker B3: on a point-sampled two-cycle
/// draw with `CVG_X_ALPHA`, opaque identical neighbors, cycle 0 `(TEXEL0, ONE)`,
/// and cycle 1 `COMBINED` passthrough, `sprite_kept()` evaluates cycle 1 with
/// `combiner_alpha_in = 0.0` so `sprite_edge` must preserve center-only
/// `sprite_kept`/`sprite_finish` cutout semantics (black `[0, 0, 0]`) wherever
/// `geometric_weight > 0.0` while returning raw `e` (red `[255, 0, 0]`) where
/// `geometric_weight <= 0.0`.
#[test]
fn sprite_edge_preserves_two_cycle_cvg_x_alpha_cutout_on_identical_neighbors() {
    const TEX_ADDR: u32 = 0x2000;
    const CVG_X_ALPHA: u32 = 0x1000;
    const RED_5551: u16 = 0xf801;
    // Cycle 0: RGB = TEXEL0 (1), Alpha = ONE (6).
    // Cycle 1: RGB = COMBINED (0), Alpha = COMBINED (0) (G_CC_PASS2).
    const COMBINE_TWO_CYCLE_CUTOUT: [u32; 2] = [
        word(0x3c, 0x00ff_ffff),
        (15 << 28)
            | (15 << 24)
            | (7 << 21)
            | (7 << 18)
            | (1 << 15)
            | (7 << 12)
            | (6 << 9)
            | (0 << 6)
            | (7 << 3)
            | 0,
    ];

    let (w, h) = (16u32, 16u32);
    let mut guest = CustomGuest::new(w, h, PresentationGeometryScale::X4);
    guest
        .backend
        .presentation_geometry_control()
        .set_sprite_filter(crate::PresentationSpriteFilter::EdgeSmooth);

    // 8x8 solid opaque red texture so every neighbor equals the center texel.
    for texel in 0..(8 * 8usize) {
        let off = TEX_ADDR as usize + texel * 2;
        guest.memory[off..off + 2].copy_from_slice(&RED_5551.to_be_bytes());
    }

    let mut words = Vec::new();
    words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
    words.extend(fill_cycle_other_mode(0));
    // Clear to bright blue so any uncovered pixel stands out immediately.
    words.extend(set_fill_color(0x003f_003f));
    words.extend(fill_rectangle(0, 0, w - 1, h - 1));
    words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
    words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
    words.extend(load_sync());
    words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
    words.extend([
        word(SET_TILE, (2 << 19) | (2 << 9)),
        (3 << 14) | (3 << 4),
    ]);
    words.extend(set_tile_size_words(0, 7 * 4, 7 * 4));
    words.extend(crate::wire_words::set_other_mode_bits(
        TWO_CYCLE,
        0,
        CVG_X_ALPHA,
    ));
    words.extend(set_prim_color(0, 0, 0x0000_0000));
    words.extend(COMBINE_TWO_CYCLE_CUTOUT);

    // Strictly complementary triangles partitioning the full 16x16 quad across
    // the diagonal x = w - y, at 1 texel/guest-px (4x4 host pixels per texel at
    // 4x). In every 4x4 texel cell, the 4 center host pixels (ix, iy in {1, 2})
    // have geometric_weight == 0 and the 12 perimeter/corner host pixels
    // (ix in {0, 3} or iy in {0, 3}) have geometric_weight > 0.
    let bot = crate::wire_words::line(h as i16);
    let diag = -((w as i32) << 16) / h as i32;
    let upper = crate::wire_words::EdgeWords {
        lft: true,
        yl: bot,
        ym: 0,
        yh: 0,
        xh: crate::wire_words::px(0),
        dxhdy: 0,
        xm: crate::wire_words::px(w as i32),
        dxmdy: diag,
        xl: crate::wire_words::px(w as i32),
        dxldy: diag,
        ..crate::wire_words::EdgeWords::zeroed()
    };
    let lower = crate::wire_words::EdgeWords {
        lft: false,
        yl: bot,
        ym: bot,
        yh: 0,
        xh: crate::wire_words::px(w as i32),
        dxhdy: 0,
        xm: crate::wire_words::px(w as i32),
        dxmdy: diag,
        xl: crate::wire_words::px(0),
        dxldy: 0,
        ..crate::wire_words::EdgeWords::zeroed()
    };
    let step = 32 << 16;
    for tri in [upper, lower] {
        let s0 = if tri.lft { 0 } else { (w as i32) * step };
        words.extend(tri.words(0, 0x0a));
        words.extend(crate::wire_words::coefficient_halves(
            [s0, 0, 0, 0],
            [step, 0, 0, 0],
            [0, step, 0, 0],
            [0, step, 0, 0],
        ));
    }
    guest.submit(words);

    let (_native, img) = guest.present();
    assert_eq!((img.width, img.height), (64, 64));

    // Verify 100% quad coverage (zero uncovered blue background pixels) and the
    // exact per-texel cutout pattern across both upper-left and lower-right
    // triangles: positive-geometric-weight perimeter/corner pixels must be
    // black [0, 0, 0] and zero-geometric-weight center pixels must be red
    // [255, 0, 0].
    for y in 0..img.height {
        for x in 0..img.width {
            let actual = img.at(x, y);
            assert_ne!(
                actual,
                [0, 0, 255],
                "pixel ({x}, {y}) must be covered by the complementary quad (found blue background)"
            );
            let is_center = matches!(x % 4, 1 | 2) && matches!(y % 4, 1 | 2);
            let expected = if is_center { [255, 0, 0] } else { [0, 0, 0] };
            assert_eq!(
                actual, expected,
                "pixel ({x}, {y}) (center={is_center}) must match exact two-cycle CVG_X_ALPHA cutout semantics"
            );
        }
    }
    // Spot-check known covered coordinates in both triangles (upper-left & lower-right).
    assert_eq!(img.at(8, 8), [0, 0, 0], "upper-left covered texel corner must be cutout black");
    assert_eq!(img.at(9, 9), [255, 0, 0], "upper-left covered texel center must be raw red");
    assert_eq!(img.at(52, 52), [0, 0, 0], "lower-right covered texel corner must be cutout black");
    assert_eq!(img.at(53, 53), [255, 0, 0], "lower-right covered texel center must be raw red");
}

/// Build a Guest with custom framebuffer dimensions and RDRAM layout size for
/// exact resolution / aspect-ratio seam reproduction (e.g. 320x240 4:3).
struct CustomGuest {
    backend: WgpuBackend,
    session: RawDpcAbiSession,
    memory: Vec<u8>,
    layout_bytes: u32,
    fb_addr: u32,
    z_addr: u32,
    width: u32,
    height: u32,
}

impl CustomGuest {
    fn new(width: u32, height: u32, scale: PresentationGeometryScale) -> Self {
        let fb_bytes = width * height * 2;
        let fb_addr = 0x10000u32;
        let z_addr = (fb_addr + fb_bytes + 0xfff) & !0xfff;
        let layout_bytes = ((z_addr + fb_bytes + 0x10000) & !0xfff).max(0x80000);
        let (mut backend, session) = WgpuBackend::try_new().unwrap();
        backend
            .create_inner(&fn64_render::RenderConfig {
                width,
                height,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        backend.enable_presented_post_vi_field_delivery().unwrap();
        let control = backend.presentation_geometry_control();
        control.set_msaa(PresentationMsaa::Off);
        control.set_scale(Some(scale));
        Self {
            backend,
            session,
            memory: vec![0; layout_bytes as usize],
            layout_bytes,
            fb_addr,
            z_addr,
            width,
            height,
        }
    }

    fn submit(&mut self, words: Vec<u32>) {
        let planned = self
            .backend
            .plan_raw_dpc(
                self.session
                    .plan_request(capture_in_layout(words, self.layout_bytes)),
            )
            .unwrap();
        let reads = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let start = read.range().start().get() as usize;
                    let end = start + read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, self.memory[start..end].to_vec()).unwrap()
                })
                .collect(),
        );
        let bound = self.session.finalize_and_submit(planned, reads).unwrap();
        let submission = bound.submission();
        let prepared = self.backend.execute_raw_dpc(bound).unwrap();
        let writes = self.backend.staged_guest_render_target_writes(submission);
        let committed = self
            .session
            .commit_guest_render_target_writes(prepared, writes.clone())
            .unwrap();
        let payloads = self.backend.committed_guest_render_target_bytes(submission);
        for (write, bytes) in writes.iter().zip(&payloads) {
            let ResourceRegion::Rdram { range, .. } = write.access().region() else {
                panic!("a render target lives in RDRAM");
            };
            let start = range.start().get() as usize;
            self.memory[start..start + bytes.len()].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        self.backend
            .publish_raw_dpc(self.session.seal_publication(committed, ready).unwrap());
    }

    fn try_present(
        &mut self,
    ) -> Result<(Image, Image), fn64_render::PresentationGeometryUnavailable> {
        let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        fn64_runtime::RdramViewMut::from_storage(&mut storage)
            .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), &self.memory);
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 0x0202;
        words[1] = self.fb_addr;
        words[2] = self.width;
        words[9] = self.width;
        words[10] = self.height * 2;
        words[12] = 1024;
        words[13] = 1024;
        self.backend
            .present(PresentRequest::live(
                ViPresentation {
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                    ..Default::default()
                },
                fn64_runtime::PhysicalRdramRead::from_storage(&storage),
            ))
            .unwrap();
        let PresentedPostViFieldAvailability::Ready(native) =
            self.backend.take_presented_post_vi_field()
        else {
            panic!("the native field is always delivered");
        };
        let native_img = Image {
            width: native.width(),
            height: native.height(),
            rgba: native.rgba8().to_vec(),
        };
        let field = self
            .backend
            .presentation_geometry_control()
            .wait_for_field(
                &native,
                self.backend.diagnostic_wait_timeout(Duration::from_secs(10)),
            )?;
        let high = field.presentation_geometry().expect("a replayed field");
        let high_img = Image {
            width: high.width(),
            height: high.height(),
            rgba: high.rgba8().to_vec(),
        };
        Ok((native_img, high_img))
    }

    fn present(&mut self) -> (Image, Image) {
        self.try_present().unwrap()
    }
}

/// Serialized qualification sample. Time VI delivery through the final cropped
/// device copy, including worker dispatch and GPU completion. No readback or
/// guest packet construction is inside the sample, and every field rerasterizes.
#[test]
#[ignore = "run alone with --nocapture for process-wide pipeline and service measurements"]
fn resident_4x_service_time() {
    use crate::wire_words::{line, px, EdgeWords};
    use std::time::Instant;

    let request = crate::UninitializedTrianglePipeline::new(crate::HeadlessBackend::AnyNative);
    let crate::TrianglePipelineDeviceOutcome::Ready(owner) =
        pollster::block_on(request.request()).unwrap()
    else {
        panic!("host GPU required")
    };
    let (device, queue) = (owner.device(), owner.queue());
    let mut guest = CustomGuest::new(320, 240, PresentationGeometryScale::X4);
    let control = guest.backend.presentation_geometry_control();
    assert!(control.attach_shared_device(
        device.clone(),
        queue.clone(),
        owner.adapter_info().clone(),
    ));
    control.disable_raster_reuse();
    control.set_msaa(PresentationMsaa::X4);
    control.set_compose_mode(crate::PresentationComposeMode::Direct);
    let mut packet = vec![word(SET_COLOR_IMAGE, (2 << 19) | 319), guest.fb_addr];
    packet.extend(fill_cycle_other_mode(0));
    packet.extend(set_fill_color(0x0001_0001));
    packet.extend(fill_rectangle(0, 0, 319, 239));
    packet.extend(set_other_mode(ONE_CYCLE, 0));
    packet.extend([word(0x3c, 0x00ff_ffff), 0xfffd_f6db]);
    for y in 0..8 {
        for x in 0..10 {
            packet.extend(set_prim_color(
                0,
                0,
                if (x + i32::from(y)) % 2 == 0 {
                    RED
                } else {
                    GREEN
                },
            ));
            packet.extend(
                EdgeWords {
                    lft: true,
                    yh: line(y * 30),
                    ym: line(y * 30),
                    yl: line(y * 30 + 30),
                    xh: px(x * 32),
                    xm: px(x * 32 + 32),
                    xl: px(x * 32 + 32),
                    dxldy: -px(32) / 30,
                    ..EdgeWords::zeroed()
                }
                .words(0, 0x08),
            );
        }
    }
    guest.submit(packet);
    let memory = guest.memory.clone();
    let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    fn64_runtime::RdramViewMut::from_storage(&mut storage)
        .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), &memory);
    let mut regs = [0; ViScanoutRegisters::WORD_COUNT];
    regs[0] = 0x0202;
    regs[1] = guest.fb_addr;
    regs[2] = 320;
    regs[9] = 320;
    regs[10] = 480;
    regs[12] = 1024;
    regs[13] = 1024;
    let crop = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("resident service crop"),
        size: wgpu::Extent3d {
            width: 1248,
            height: 928,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let mut samples = Vec::with_capacity(120);
    let mut reference = None;
    let mut pipelines = 0;
    for tick in 0..136 {
        if tick == 16 {
            pipelines = crate::pipeline_timing::pipeline_totals().0;
        }
        let start = Instant::now();
        guest
            .backend
            .present(PresentRequest::live(
                ViPresentation {
                    noise_seed: tick,
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(regs)),
                    ..Default::default()
                },
                fn64_runtime::PhysicalRdramRead::from_storage(&storage),
            ))
            .unwrap();
        let PresentedPostViFieldAvailability::Ready(native) =
            guest.backend.take_presented_post_vi_field()
        else {
            panic!("native field required")
        };
        let field = control
            .wait_for_field(&native, owner.poll_timeout())
            .unwrap();
        let high = field.presentation_geometry().unwrap();
        let image = high
            .resident_image()
            .unwrap()
            .as_any()
            .downcast_ref::<crate::GpuComposedImage>()
            .unwrap();
        assert_eq!(image.device(), device);
        assert_eq!((high.width(), high.height()), (1280, 960));
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut src = image.texture().as_image_copy();
        src.origin = wgpu::Origin3d { x: 16, y: 16, z: 0 };
        encoder.copy_texture_to_texture(src, crop.as_image_copy(), crop.size());
        let fence = queue.submit([encoder.finish()]);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(fence),
                timeout: Some(owner.poll_timeout()),
            })
            .unwrap();
        assert!(control.wait_until_worker_idle(owner.poll_timeout()));
        if tick >= 16 {
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        if tick == 0 {
            reference = Some((native.rgba8().to_vec(), high.rgba8().to_vec()));
        } else if tick == 135 {
            let (lo, hi) = reference.as_ref().unwrap();
            assert!(lo == native.rgba8() && hi == high.rgba8());
            assert!(hi.as_chunks::<4>().0.iter().any(|p| p[0] > 240));
        }
    }
    assert!(memory == guest.memory);
    assert_eq!(control.unretired_reuses(), 0);
    assert_eq!(crate::pipeline_timing::pipeline_totals().0, pipelines);
    samples.sort_by(f64::total_cmp);
    eprintln!(
        "{} {:?} 4x MSAA 120 fields, p50={:.3} ms p95={:.3} ms, 0 pipeline builds",
        owner.adapter_info().name,
        owner.adapter_info().backend,
        samples[59],
        samples[113],
    );
}

/// Both commands describe the same segment x + 3(y - 208) = 100 + 1/256.
/// Only the left triangle extends above it.
#[test]
fn unequal_height_neighbors_keep_the_same_subpixel_diagonal() {
    use crate::wire_words::{line, px, EdgeWords};
    let drift = px(1) / 256;
    let left = EdgeWords {
        lft: true,
        yh: 0,
        ym: line(208),
        yl: line(240),
        xh: px(4) + drift,
        xm: px(4) + drift,
        dxmdy: px(96) / 208,
        xl: px(100) + drift,
        dxldy: -px(3),
        ..EdgeWords::zeroed()
    };
    let right = EdgeWords {
        lft: false,
        yh: line(208),
        ym: line(240),
        yl: line(240),
        xh: px(100) + drift,
        xm: px(100) + drift,
        dxmdy: -px(3),
        xl: px(4) + drift,
        ..EdgeWords::zeroed()
    };
    for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
        for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
            let mut guest = CustomGuest::new(104, 240, scale);
            guest.backend.presentation_geometry_control().set_msaa(msaa);
            let mut words = vec![word(SET_COLOR_IMAGE, (2 << 19) | 103), guest.fb_addr];
            words.extend(fill_cycle_other_mode(0));
            words.extend(set_fill_color(0x0001_0001));
            words.extend(fill_rectangle(0, 0, 103, 239));
            words.extend(set_other_mode(ONE_CYCLE, 0));
            words.extend([word(0x3c, 0x00ff_ffff), 0xfffd_f6db]);
            words.extend(set_prim_color(0, 0, 0xffff_ffff));
            words.extend(left.words(0, 0x08));
            words.extend(right.words(0, 0x08));
            guest.submit(words);
            let (native, high) = guest.present();
            for image in [&native, &high] {
                let density = image.width / 104;
                let holes = (208 * density..240 * density)
                    .flat_map(|y| (4 * density..100 * density).map(move |x| (x, y)))
                    .filter(|&(x, y)| image.at(x, y)[0] < 248)
                    .count();
                assert_eq!(holes, 0, "{scale:?}/{msaa:?} at {density}x");
            }
        }
    }
}

/// Two adjacent `RawTriangle`s form a 320x240 fade with Q16.16 truncated
/// diagonal slope `dxhdy = -87381`, plus +/-1 LSB slope perturbations on a
/// 16x16 45-degree diagonal whose edge passes through every pixel center.
/// Every pixel in the upscaled fade must carry the exact uniform 1x-blended
/// color with zero bright gap pixels and zero dark double-blended pixels.
#[test]
fn translucent_fullscreen_fade_diagonal_has_zero_seam_at_2x_and_4x() {
    // 1) Exact 320x240 4:3 fade quad (dxhdy = -(320 << 16) / 240 = -87381).
    let (w, h) = (320u32, 240u32);
    let bottom = crate::wire_words::line(h as i16);
    let diag_slope = -((w as i32) << 16) / (h as i32);
    assert_eq!(diag_slope, -87_381);

    let make_fade_quad =
        |width: u32, height: u32, fb_addr: u32, z_addr: u32, slope: i32, brighten: bool| {
            let bot = crate::wire_words::line(height as i16);
            let right = width as i32;
            let mut words = Vec::new();
            let clear = if brighten { 0x0001_0001 } else { 0xffff_ffff };
            let fade = if brighten { 0xffff_ff80 } else { 0x0000_0080 };
            words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (width - 1)), fb_addr]);
            words.extend(fill_cycle_other_mode(0));
            words.extend(set_fill_color(clear));
            words.extend(fill_rectangle(0, 0, width - 1, height - 1));
            // Configure 1-cycle translucent fade at alpha 0x80 (5-bit = 16/31).
            words.extend([word(0x3e, 0), z_addr]);
            words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (width - 1)), fb_addr]);
            let dither = if brighten { (3 << 6) | (3 << 4) } else { 0 };
            words.extend(crate::wire_words::set_other_mode_bits(
                ONE_CYCLE,
                dither,
                TRANSLUCENT,
            ));
            words.extend([word(0x3c, 0x00ff_ffff), 0xfffd_f6db]);
            words.extend(set_prim_color(0, 0, fade));
            // Triangle 1 (upper-left): (0,0), (0,height), (width,0)
            let tri1 = crate::wire_words::EdgeWords {
                lft: true,
                yl: bot,
                ym: 0,
                yh: 0,
                xh: crate::wire_words::px(0),
                dxhdy: 0,
                xm: crate::wire_words::px(right),
                dxmdy: 0,
                xl: crate::wire_words::px(right),
                dxldy: slope,
                ..crate::wire_words::EdgeWords::zeroed()
            };
            // Triangle 2 (lower-right): (width,0), (0,height), (width,height)
            let tri2 = crate::wire_words::EdgeWords {
                lft: true,
                yl: bot,
                ym: bot,
                yh: 0,
                xh: crate::wire_words::px(right),
                dxhdy: slope,
                xm: crate::wire_words::px(right),
                dxmdy: 0,
                xl: crate::wire_words::px(right),
                dxldy: 0,
                ..crate::wire_words::EdgeWords::zeroed()
            };
            words.extend(tri1.words(0, 0x08));
            words.extend(tri2.words(0, 0x08));
            words
        };

    for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
        for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
            let mut guest = CustomGuest::new(w, h, scale);
            guest.backend.presentation_geometry_control().set_msaa(msaa);
            let words = make_fade_quad(w, h, guest.fb_addr, guest.z_addr, diag_slope, false);
            guest.submit(words);
            let (native, high) = guest.present();
            let baseline = native.at(4, 4);
            assert!((110..=140).contains(&baseline[0]));
            assert!(
                native
                    .rgba
                    .chunks_exact(4)
                    .all(|pixel| pixel[..3] == baseline),
                "non-AA shared edge blended more or less than once"
            );
            let expected = high.at(4, 4);
            // 50% black over white (~123); unfaded gap is ~255, double-blend is ~60.
            assert!(
                (110..=140).contains(&expected[0]),
                "unexpected fade baseline {expected:?}"
            );
            for y in 0..high.height {
                for x in 0..high.width {
                    let px = high.at(x, y);
                    assert_eq!(
                        px, expected,
                        "320x240 fade seam at {scale:?}/{msaa:?} ({x},{y}): got {px:?}, expected {expected:?}"
                    );
                }
            }
        }
    }

    let mut guest = CustomGuest::new(w, h, PresentationGeometryScale::X2);
    guest.submit(make_fade_quad(
        w,
        h,
        guest.fb_addr,
        guest.z_addr,
        diag_slope,
        true,
    ));
    let (native, _) = guest.present();
    let baseline = native.at(4, 4);
    assert!((110..=140).contains(&baseline[0]));
    assert!(
        native
            .rgba
            .chunks_exact(4)
            .all(|pixel| pixel[..3] == baseline),
        "non-AA shared edge blended more or less than once"
    );

    // 2) 16x16 45-degree diagonal (pixel centers lie directly on x + y = 16)
    // with both +1 and -1 LSB Q16.16 slope drift.
    for slope_drift in [-65_535i32, -65_537i32] {
        for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
            for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
                let mut guest = CustomGuest::new(16, 16, scale);
                guest.backend.presentation_geometry_control().set_msaa(msaa);
                let words = make_fade_quad(16, 16, guest.fb_addr, guest.z_addr, slope_drift, false);
                guest.submit(words);
                let (_native, high) = guest.present();
                let expected = high.at(1, 1);
                for y in 0..high.height {
                    for x in 0..high.width {
                        let px = high.at(x, y);
                        assert_eq!(
                            px, expected,
                            "16x16 drift={slope_drift} fade seam at {scale:?}/{msaa:?} ({x},{y}): got {px:?}, expected {expected:?}"
                        );
                    }
                }
            }
        }
    }
    let _ = bottom;
}

/// Reproduces `f9ad43f64c3a`-style inter-texture / adjacent-polygon seams:
/// two adjacent perspective-textured, Z-buffered 3D triangles sharing a sloped
/// diagonal with distinct per-triangle W normalizations (~3.8x ratio), Q16.16
/// diagonal slope drift, and a wrapping 8x8 tile whose wrap-around sentinel
/// texel (index 7) is blue while interior texels (0..7) are green.
///
/// Asserts zero magenta background cracks and zero blue wrap-around seams at
/// 1x (guest), 2x, and 4x under both Point and 3-point Bilinear filtering and
/// both MSAA Off and 4x MSAA.
#[test]
fn adjacent_textured_3d_triangles_with_distinct_w_scales_have_no_edge_or_uv_seams() {
    // 16x16 quad in RDRAM with 8x8 RGBA16 texture at 0x2000.
    // Texels s in 0..7, t in 0..7 are opaque green (0x07c1); wrap sentinel
    // s == 7 or t == 7 is opaque blue (0x003f).
    const TEX_ADDR: u32 = 0x2000;
    const GREEN_5551: u16 = 0x07c1;
    const BLUE_5551: u16 = 0x003f;
    const MAGENTA_5551: u16 = 0xf83f;
    // SetCombine 1-cycle: output TEXEL0 directly (0 - 0) * 0 + TEXEL0.
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];
    const BILINEAR_HIGH: u32 = 2 << 12;

    let build_textured_tri = |edges: crate::wire_words::EdgeWords,
                              w_scale: f32,
                              z_at: &dyn Fn(f32, f32) -> f32,
                              s_at: &dyn Fn(f32, f32) -> f32,
                              t_at: &dyn Fn(f32, f32) -> f32|
     -> Vec<u32> {
        let yh = f32::from(edges.yh) / 4.0;
        let y_floor = yh.floor();
        let xh = edges.xh as f32 / 65536.0;
        let dxhdy = edges.dxhdy as f32 / 65536.0;

        // Solve linear (s*w, t*w, w) and z planes from the three corners of the
        // 16x16 quad covered by this triangle. Since s(x,y) = x * (5/16) and
        // t(x,y) = y * (5/16) and w(x,y) = w_scale * (1.0 - 0.02*x + 0.01*y)
        // is non-constant across the shared diagonal, both triangles have
        // genuine perspective foreshortening with different per-triangle W
        // normalization scales.
        let (x0, y0) = (xh, y_floor);
        let (x1, y1) = (xh + dxhdy * 16.0, y_floor + 16.0);
        let (x2, y2) = (edges.xl as f32 / 65536.0, f32::from(edges.ym) / 4.0);
        let w_at = |x: f32, y: f32| -> f32 { w_scale * (1.0 - 0.015 * x + 0.01 * y) };
        let solve_plane = |f: &dyn Fn(f32, f32) -> f32| -> (i32, i32, i32, i32) {
            let v0 = f(x0, y0);
            let v1 = f(x1, y1);
            let v2 = f(x2, y2);
            let denom = (x2 - x0) * (y1 - y0) - (x1 - x0) * (y2 - y0);
            let dx = ((v2 - v0) * (y1 - y0) - (v1 - v0) * (y2 - y0)) / denom;
            let dy = ((x2 - x0) * (v1 - v0) - (x1 - x0) * (v2 - v0)) / denom;
            let de = dy + dx * dxhdy;
            let q = |v: f32| (v * 65536.0).round() as i32;
            (q(v0), q(dx), q(de), q(dy))
        };
        // In RDP perspective coordinates: W is S15.16 (e.g. 7500..28000) and
        // S/T are `texels * (W / 1024.0)`, so `tcdiv` recovers `texels * 32`
        // (S10.5) at 1x and `decode_texture` recovers `(S/W) * 1024 = texels`.
        let (s0, dsdx, dsde, dsdy) = solve_plane(&|x, y| s_at(x, y) * (w_at(x, y) / 1024.0));
        let (t0, dtdx, dtde, dtdy) = solve_plane(&|x, y| t_at(x, y) * (w_at(x, y) / 1024.0));
        let (w0, dwdx, dwde, dwdy) = solve_plane(&w_at);
        let (z0, dzdx, dzde, dzdy) = solve_plane(z_at);

        // Opcode 0x0b = textured + z-buffered triangle (no shade).
        let mut out = edges.words(0, 0x0b).to_vec();
        out.extend(crate::wire_words::coefficient_halves(
            [s0, t0, w0, 0],
            [dsdx, dtdx, dwdx, 0],
            [dsde, dtde, dwde, 0],
            [dsdy, dtdy, dwdy, 0],
        ));
        out.extend([z0 as u32, dzdx as u32, dzde as u32, dzdy as u32]);
        out
    };

    for filter_high in [0u32, BILINEAR_HIGH] {
        for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
            for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
                let (w, h) = (16u32, 16u32);
                let mut guest = CustomGuest::new(w, h, scale);
                guest.backend.presentation_geometry_control().set_msaa(msaa);
                // Populate 8x8 RGBA16 texture in guest RDRAM.
                for ty in 0..8u32 {
                    for tx in 0..8u32 {
                        let texel = if tx == 7 || ty == 7 {
                            BLUE_5551
                        } else {
                            GREEN_5551
                        };
                        let off = (TEX_ADDR + (ty * 8 + tx) * 2) as usize;
                        guest.memory[off..off + 2].copy_from_slice(&texel.to_be_bytes());
                    }
                }
                let mut words = Vec::new();
                // Clear Z to far (0xfffc) and color to bright magenta (crack sentinel).
                words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.z_addr]);
                words.extend(fill_cycle_other_mode(0));
                words.extend(set_fill_color(0xfffc_fffc));
                words.extend(fill_rectangle(0, 0, w - 1, h - 1));

                words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
                words.extend(set_fill_color(
                    (u32::from(MAGENTA_5551) << 16) | u32::from(MAGENTA_5551),
                ));
                words.extend(fill_rectangle(0, 0, w - 1, h - 1));

                // Load 8x8 RGBA16 texture into TMEM at word 0, tile 0 wrapping (mask=3, clamp=0).
                words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
                // Load tile 7 (line=2 64-bit words per 8 RGBA16 texels), then LoadTile 0..7 x 0..7.
                words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
                words.extend(load_sync());
                words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
                // Render tile 0: RGBA16, line=2, mask_t=3 (bits 17:14), mask_s=3 (bits 7:4), clamp=0.
                words.extend([
                    word(SET_TILE, (2 << 19) | (2 << 9)),
                    (3 << 14) | (3 << 4),
                ]);
                words.extend(set_tile_size_words(0, 7 * 4, 7 * 4));

                words.extend([word(0x3e, 0), guest.z_addr]);
                words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
                words.extend(crate::wire_words::set_other_mode_bits(
                    ONE_CYCLE,
                    crate::wire_words::OTHER_MODE_TEXTURE_PERSPECTIVE | filter_high,
                    Z_COMPARE_UPDATE,
                ));
                words.extend(COMBINE_TEXEL0);

                // UVs run [0.0, 5.0] across [0, 16] so boundaries touch u=0, v=0.
                let s_at = |x: f32, _y: f32| x * (5.0 / 16.0);
                let t_at = |_x: f32, y: f32| y * (5.0 / 16.0);
                let z_at = |x: f32, y: f32| 8000.0 + 120.0 * x + 90.0 * y;

                let bot = crate::wire_words::line(h as i16);
                let tri1 = crate::wire_words::EdgeWords {
                    lft: true,
                    yl: bot,
                    ym: 0,
                    yh: 0,
                    xh: crate::wire_words::px(0),
                    dxhdy: 0,
                    xm: crate::wire_words::px(w as i32),
                    dxmdy: 0,
                    xl: crate::wire_words::px(w as i32),
                    dxldy: -65_535,
                    ..crate::wire_words::EdgeWords::zeroed()
                };
                let tri2 = crate::wire_words::EdgeWords {
                    lft: true,
                    yl: bot,
                    ym: bot,
                    yh: 0,
                    xh: crate::wire_words::px(w as i32),
                    dxhdy: -65_535,
                    xm: crate::wire_words::px(w as i32),
                    dxmdy: 0,
                    xl: crate::wire_words::px(w as i32),
                    dxldy: 0,
                    ..crate::wire_words::EdgeWords::zeroed()
                };
                // Distinct per-triangle W normalizations (28000 vs 7500 -> 3.73x ratio).
                words.extend(build_textured_tri(tri1, 28_000.0, &z_at, &s_at, &t_at));
                words.extend(build_textured_tri(tri2, 7_500.0, &z_at, &s_at, &t_at));

                guest.submit(words);
                let (native, high) = guest.present();
                for (label, img) in [("1x", &native), ("upscaled", &high)] {
                    for y in 0..img.height {
                        for x in 0..img.width {
                            let [r, g, b] = img.at(x, y);
                            assert!(
                                r == 0 && g >= 248 && b == 0,
                                "{label} filter={filter_high:#x} {scale:?}/{msaa:?} seam/crack at ({x},{y}): rgb=[{r},{g},{b}] (magenta=edge crack, blue=UV wrap seam)"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Proves 2-cycle `host_texel1` matches `host_sample` centering and wrap
/// clamping on bilinear wrapping `TextureRectangle` draws at 2x and 4x.
#[test]
fn two_cycle_texrect_texel1_matches_texel0_without_wrap_seam() {
    const TEX_ADDR: u32 = 0x2000;
    const GREEN_5551: u16 = 0x07c1;
    const BLUE_5551: u16 = 0x003f;
    // 2-cycle combiner: cycle 0 outputs TEXEL1 (color_d0 = 2, alpha_d0 = 2),
    // cycle 1 passes COMBINED (color_d1 = 0, alpha_d1 = 0).
    // Standard 1-cycle/2-cycle SetCombine fields:
    //   a0=31(0), c0=31(0), Aa0=7(0), Ac0=7(0), a1=31(0), c1=31(0) -> low = 0x00ff_ffff
    //   b0=15(0), b1=15(0), Aa1=7(0), Ac1=7(0), d0=2(TEXEL1), Ab0=7(0), Ad0=2(TEXEL1), d1=0(COMBINED), Ab1=7(0), Ad1=0(COMBINED)
    let combine_two_cycle_texel1 = crate::wire_words::set_combine(
        0x00ff_ffff,
        (15 << 28) | (15 << 24) | (7 << 21) | (7 << 18) | (2 << 15) | (7 << 12) | (2 << 9) | (7 << 3),
    );
    const BILINEAR_HIGH: u32 = 2 << 12;

    for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
        for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
            let (w, h) = (16u32, 16u32);
            let mut guest = CustomGuest::new(w, h, scale);
            guest.backend.presentation_geometry_control().set_msaa(msaa);
            for ty in 0..8u32 {
                for tx in 0..8u32 {
                    // Column 7 and row 7 are blue wrap sentinels; 0..7 are green.
                    let texel = if tx == 7 || ty == 7 {
                        BLUE_5551
                    } else {
                        GREEN_5551
                    };
                    let off = (TEX_ADDR + (ty * 8 + tx) * 2) as usize;
                    guest.memory[off..off + 2].copy_from_slice(&texel.to_be_bytes());
                }
            }
            let mut words = Vec::new();
            words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
            words.extend(fill_cycle_other_mode(0));
            words.extend(set_fill_color(0x0001_0001));
            words.extend(fill_rectangle(0, 0, w - 1, h - 1));

            words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
            words.extend(load_sync());
            words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
            // Bind both tile 0 and tile 1 to the same wrapping 8x8 TMEM image.
            for tile in [0u32, 1] {
                words.extend([
                    word(SET_TILE, (2 << 19) | (2 << 9)),
                    (tile << 24) | (3 << 14) | (3 << 4),
                ]);
                words.extend(set_tile_size_words(tile, 7 * 4, 7 * 4));
            }

            words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
            words.extend(crate::wire_words::set_other_mode_bits(
                TWO_CYCLE,
                BILINEAR_HIGH,
                0,
            ));
            words.extend(combine_two_cycle_texel1);
            // TextureRectangle 0..7 x 0..7 with s=0, t=0, dsdx=1024 (1.0), dtdy=1024 (1.0):
            // 1x sampled texels are strictly 0..=6 (never touching blue sentinel 7).
            // Without guest-pixel centering + wrap clamping in host_texel1,
            // subpixel row/col 0 samples negative S/T and wraps into blue sentinel 7!
            words.extend([
                word(0x24, ((7 * 4) << 12) | (7 * 4)),
                0, // tile 0, ulx=0, uly=0
                0, // uls=0, ult=0
                (1024u32 << 16) | 1024u32,
            ]);
            guest.submit(words);
            let (_native, high) = guest.present();
            let s = scale.factor();
            for y in 0..(7 * s) {
                for x in 0..(7 * s) {
                    let [r, g, b] = high.at(x, y);
                    assert!(
                        r == 0 && g >= 248 && b == 0,
                        "2-cycle texel1 wrap seam at {scale:?}/{msaa:?} ({x},{y}): rgb=[{r},{g},{b}]"
                    );
                }
            }
        }
    }
}

/// Reproduces the skybox vertical seam at 2x/4x HD (both MSAA Off and 4x MSAA)
/// caused when RSP 16-bit `VRCP` reciprocal error on a long major diagonal edge
/// (`dxhdy`) makes `x_H(yl)` diverge from `x_L(yl)` by ~0.17 guest pixels while
/// adjacent faces share the exact Q16.16 minor edge (`dxldy == dxmdy`).
///
/// Collapsing each `RawTriangle` to 3 vertices discards `dxldy`/`xm`/`dxmdy`,
/// pulling the shared edge apart and exposing the magenta clear color along the
/// slanted seam at 2x/4x even though 1x hardware edge-walking is seamless.
#[test]
fn vrcp_drifted_adjacent_skybox_triangles_have_zero_seam_at_2x_and_4x() {
    const TEX_ADDR: u32 = 0x2000;
    const SKY_5551: u16 = 0x843f; // calm purple-blue sky
    const MAGENTA_5551: u16 = 0xf83f; // high-contrast crack sentinel
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];
    const BILINEAR_HIGH: u32 = 2 << 12;

    let (w, h) = (64u32, 64u32);
    let build_sky_tri = |edges: crate::wire_words::EdgeWords| -> Vec<u32> {
        let mut out = edges.words(0, 0x0a).to_vec();
        // Constant perspective W = 4096 (0x1000 << 16) and linear S/T inside
        // [1..6] texels of the 8x8 tile (mask=0 implicit clamp).
        out.extend(crate::wire_words::coefficient_halves(
            [16 << 16, 16 << 16, 4096 << 16, 0],
            [0x0000_0200, 0, 0, 0],
            [0, 0x0000_0200, 0, 0],
            [0, 0x0000_0200, 0, 0],
        ));
        out
    };

    // Left skybox face (`lft = true`, `yh = 0`, `ym = 8`, `yl = 64`):
    //   - Major edge H starts at (0, 0) and is VRCP-drifted so x_H(64) = 29.81
    //     instead of 30.00 (0.19 guest-pixel drift, ~0.76 px at 4x HD!).
    //   - Lower minor edge L carries the true slanted seam:
    //     xl = 32.0 at ym = 8.0, dxldy = -2341 (~ -0.035721 px/line),
    //     reaching x_L(64) = 32.0 - 0.035721 * 56 = 29.9996.
    //   - Upper minor edge M runs from (0, 0) to (32.0, 8.0) with dxmdy = +4.0.
    let left_face = crate::wire_words::EdgeWords {
        lft: true,
        yh: crate::wire_words::line(0),
        ym: crate::wire_words::line(8),
        yl: crate::wire_words::line(64),
        xh: crate::wire_words::px(0),
        dxhdy: 30_525, // 0.465775 * 64 = 29.8096 (0.19 px left of x_L(64))
        xm: crate::wire_words::px(0),
        dxmdy: crate::wire_words::px(4),
        xl: crate::wire_words::px(32),
        dxldy: -2_341,
        ..crate::wire_words::EdgeWords::zeroed()
    };
    // Fill upper-left corner above left_face's M edge so the full strip x in 20..44, y in 8..64 is covered.
    let right_face = crate::wire_words::EdgeWords {
        lft: false,
        yh: crate::wire_words::line(8),
        ym: crate::wire_words::line(64),
        yl: crate::wire_words::line(64),
        xh: crate::wire_words::px(64),
        dxhdy: 0,
        xm: crate::wire_words::px(32),
        dxmdy: -2_341, // exact same Q16.16 slanted seam as left_face.dxldy!
        xl: crate::wire_words::px(30),
        dxldy: 0,
        ..crate::wire_words::EdgeWords::zeroed()
    };
    // Companion triangle covering the left half below left_face's H edge.
    let left_fill = crate::wire_words::EdgeWords {
        lft: true,
        yh: crate::wire_words::line(0),
        ym: crate::wire_words::line(64),
        yl: crate::wire_words::line(64),
        xh: crate::wire_words::px(0),
        dxhdy: 0,
        xm: crate::wire_words::px(0),
        dxmdy: 30_525,
        xl: crate::wire_words::px(0),
        dxldy: 0,
        ..crate::wire_words::EdgeWords::zeroed()
    };

    for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
        for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
            let mut guest = CustomGuest::new(w, h, scale);
            guest.backend.presentation_geometry_control().set_msaa(msaa);
            for i in 0..64usize {
                let off = TEX_ADDR as usize + i * 2;
                guest.memory[off..off + 2].copy_from_slice(&SKY_5551.to_be_bytes());
            }

            let mut words = Vec::new();
            words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
            words.extend(fill_cycle_other_mode(0));
            words.extend(set_fill_color(
                (u32::from(MAGENTA_5551) << 16) | u32::from(MAGENTA_5551),
            ));
            words.extend(fill_rectangle(0, 0, w - 1, h - 1));

            // Load 8x8 RGBA16 sky texture into tile 0 with mask=0 (implicit clamp).
            words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
            words.extend(load_sync());
            words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 0]);
            words.extend(set_tile_size_words(0, 7 * 4, 7 * 4));

            words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
            // Disable RGB/alpha dither (`(3 << 6) | (3 << 4)`) so every sky
            // pixel carries exact uniform RGBA8 and even a 1/4 MSAA magenta
            // crack sample triggers an exact mismatch.
            words.extend(crate::wire_words::set_other_mode_bits(
                ONE_CYCLE,
                crate::wire_words::OTHER_MODE_TEXTURE_PERSPECTIVE
                    | BILINEAR_HIGH
                    | (3 << 6)
                    | (3 << 4),
                0,
            ));
            words.extend(COMBINE_TEXEL0);
            words.extend(build_sky_tri(left_fill));
            words.extend(build_sky_tri(left_face));
            words.extend(build_sky_tri(right_face));

            guest.submit(words);
            let (native, high) = guest.present();
            let expected = native.at(10, 32);
            assert!(expected[0] < 200 && expected[2] > 200, "sky baseline {expected:?}");

            for (label, img) in [("1x", &native), ("upscaled", &high)] {
                let s = img.width / w;
                for y in (10 * s)..(62 * s) {
                    for x in (20 * s)..(44 * s) {
                        let px = img.at(x, y);
                        assert_eq!(
                            px, expected,
                            "{label} {scale:?}/{msaa:?} VRCP skybox seam at ({x},{y}): got {px:?}, expected {expected:?}"
                        );
                    }
                }
            }
        }
    }
}

/// Texture filter mode (`Authentic N64 3-Point / Crisp Nearest / Smooth Bilinear`)
/// toggles cleanly at runtime on one live backend, produces exact expected texel
/// interpolation at the texel cell midpoint `(sf=16, tf=16)`, preserves 100%
/// bit-identical baseline when reverted to `Authentic`, and never alters guest RDRAM.
#[test]
fn texture_filter_modes_toggle_at_runtime_and_preserve_authentic_3point_baseline() {
    use crate::{PresentationAnisotropy, PresentationTextureFilter};

    const TEX_ADDR: u32 = 0x2000;
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xffff_f279];
    const BILINEAR_HIGH: u32 = 2 << 12;

    // 2x2 RGBA16 tile with four distinct corners:
    //   (0,0) = Red   (255,   0,   0)
    //   (1,0) = Green (  0, 255,   0)
    //   (0,1) = Blue  (  0,   0, 255)
    //   (1,1) = White (255, 255, 255)
    // At exact cell midpoint (s = 0.5, t = 0.5 -> S10.5 = 16, T10.5 = 16):
    //   - Authentic N64 3-Point: sf+tf == 32 (lower triangle), weights (0, 16, 16)
    //     -> 0.5 * Green + 0.5 * Blue = (0, 128, 128) (NO Red!)
    //   - Crisp Nearest: floors to (0,0) -> Red (255, 0, 0)
    //   - Smooth Bilinear (4-tap): 0.25*(R + G + B + W) -> (128, 128, 128)
    let r16: u16 = (31 << 11) | 1;
    let g16: u16 = (31 << 6) | 1;
    let b16: u16 = (31 << 1) | 1;
    let w16: u16 = 0xffff;

    let mut guest = CustomGuest::new(16, 16, PresentationGeometryScale::X2);
    let texels = [r16, g16, b16, w16];
    for (i, &px) in texels.iter().enumerate() {
        let off = TEX_ADDR as usize + i * 2;
        guest.memory[off..off + 2].copy_from_slice(&px.to_be_bytes());
    }

    let mut words = Vec::new();
    words.extend([word(SET_COLOR_IMAGE, (2 << 19) | 15), guest.fb_addr]);
    words.extend(fill_cycle_other_mode(0));
    words.extend(set_fill_color(0x0001_0001));
    words.extend(fill_rectangle(0, 0, 15, 15));

    // Load 2x2 RGBA16 into tile 0 (line=1 word, 4 texels per row padded to 8B).
    words.extend(set_texture_image(0, 2, 2, TEX_ADDR));
    words.extend([word(SET_TILE, (2 << 19) | (1 << 9)), 7 << 24]);
    words.extend(load_sync());
    words.extend([word(0x34, 0), (7 << 24) | (4 << 12) | 4]);
    words.extend([word(SET_TILE, (2 << 19) | (1 << 9)), 0]);
    words.extend(set_tile_size_words(0, 4, 4));

    words.extend([word(SET_COLOR_IMAGE, (2 << 19) | 15), guest.fb_addr]);
    words.extend(crate::wire_words::set_other_mode_bits(
        ONE_CYCLE,
        BILINEAR_HIGH | (3 << 6) | (3 << 4),
        0,
    ));
    words.extend(COMBINE_TEXEL0);
    // Full-target non-perspective textured triangle pinned to constant S=16, T=16 (0.5, 0.5).
    let tri = crate::wire_words::EdgeWords {
        lft: true,
        yh: crate::wire_words::line(0),
        ym: crate::wire_words::line(16),
        yl: crate::wire_words::line(16),
        xh: crate::wire_words::px(0),
        xm: crate::wire_words::px(16),
        xl: crate::wire_words::px(16),
        ..crate::wire_words::EdgeWords::zeroed()
    };
    words.extend(tri.words(0, 0x0a));
    // Non-perspective `to_s10_5 = 16.0`: texcoord = 1.0 -> raw S10.5 = 16.0 (0.5 texel).
    // `decode_texture` computes `v * (1024/16384) = v / 16`, so base = 16 << 16 gives texcoord 1.0.
    words.extend(crate::wire_words::coefficient_halves(
        [16 << 16, 16 << 16, 0, 0],
        [0, 0, 0, 0],
        [0, 0, 0, 0],
        [0, 0, 0, 0],
    ));
    guest.submit(words);
    let guest_memory_before = guest.memory.clone();

    let control = guest.backend.presentation_geometry_control();
    control.set_anisotropy(PresentationAnisotropy::Off);

    // 1. Authentic N64 3-Point baseline: (0, ~128, ~128).
    control.set_texture_filter(PresentationTextureFilter::Authentic);
    let (_, authentic_1) = guest.present();
    let p_auth = authentic_1.at(16, 16);
    assert!(
        p_auth[0] <= 2 && (120..=135).contains(&p_auth[1]) && (120..=135).contains(&p_auth[2]),
        "Authentic N64 3-Point at (0.5, 0.5) must blend only G+B, got {p_auth:?}"
    );

    // 2. Runtime switch to Crisp Nearest: exact (0,0) Red (255, 0, 0).
    control.set_texture_filter(PresentationTextureFilter::Nearest);
    let (_, nearest) = guest.present();
    let p_near = nearest.at(16, 16);
    assert_eq!(
        p_near,
        [255, 0, 0],
        "Crisp Nearest at (0.5, 0.5) must pick exact (0,0) Red texel"
    );

    // 3. Runtime switch to Smooth Bilinear (4-tap): all four corners -> (~128, ~128, ~128).
    control.set_texture_filter(PresentationTextureFilter::Bilinear);
    let (_, bilinear) = guest.present();
    let p_bi = bilinear.at(16, 16);
    assert!(
        (120..=135).contains(&p_bi[0])
            && (120..=135).contains(&p_bi[1])
            && (120..=135).contains(&p_bi[2]),
        "Smooth Bilinear at (0.5, 0.5) must average all 4 corners (~128 gray), got {p_bi:?}"
    );

    // 4. Runtime switch back to Authentic matches initial baseline byte-for-byte.
    control.set_texture_filter(PresentationTextureFilter::Authentic);
    let (_, authentic_2) = guest.present();
    assert_eq!(
        authentic_2.rgba, authentic_1.rgba,
        "switching back to Authentic must match baseline bit-for-bit"
    );
    assert_eq!(
        guest.memory, guest_memory_before,
        "presentation texture filter toggles must never mutate guest RDRAM"
    );
}

/// Anisotropic filtering (`Off / 4x / 8x / 16x`) measurably sharpens a steeply
/// angled mipmapped floor (selecting the sharper mip level via minor-axis LOD
/// footprint instead of blurring to the coarse isotropic mip), switches live
/// across all levels, and matches baseline when Off.
#[test]
fn anisotropic_filtering_sharpens_angled_mipmapped_floor_and_toggles_cleanly() {
    use crate::{PresentationAnisotropy, PresentationTextureFilter};

    const TEX0_ADDR: u32 = 0x2000;
    const TEX1_ADDR: u32 = 0x2400;
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xffff_f279];
    const BILINEAR_HIGH: u32 = 2 << 12;
    const TEX_LOD_HIGH: u32 = 1 << 16;

    // Tile 0 (sharp fine mip, 4x4 RGBA16): bright green (0, 255, 0).
    // Tile 1 (coarse blurry mip, 4x4 RGBA16): dark blue (0, 0, 255).
    // Steeply angled floor: du/dx = 0.5 texels/host-px (minor), dv/dy = 4.0 texels/host-px (major, 8:1).
    //   - AF Off: isotropic footprint = 4.0 >= 1.0 -> picks Tile 1 (coarse mip = Blue!).
    //   - AF 16x: anisotropic footprint = max(0.5, 4.0 / 16.0) = 0.5 < 1.0 -> picks Tile 0 (sharp mip = Green!).
    let green16: u16 = (31 << 6) | 1;
    let blue16: u16 = (31 << 1) | 1;

    let mut guest = CustomGuest::new(32, 32, PresentationGeometryScale::X2);
    for i in 0..16usize {
        guest.memory[TEX0_ADDR as usize + i * 2..TEX0_ADDR as usize + i * 2 + 2]
            .copy_from_slice(&green16.to_be_bytes());
        guest.memory[TEX1_ADDR as usize + i * 2..TEX1_ADDR as usize + i * 2 + 2]
            .copy_from_slice(&blue16.to_be_bytes());
    }

    let mut words = Vec::new();
    words.extend([word(SET_COLOR_IMAGE, (2 << 19) | 31), guest.fb_addr]);
    words.extend(fill_cycle_other_mode(0));
    words.extend(set_fill_color(0x0001_0001));
    words.extend(fill_rectangle(0, 0, 31, 31));

    // Load Tile 0 at TMEM word 0 (4x4 RGBA16, line=1 word = 8 bytes/row, 4 rows = 4 words).
    words.extend(set_texture_image(0, 2, 4, TEX0_ADDR));
    words.extend([word(SET_TILE, (2 << 19) | (1 << 9)), 7 << 24]);
    words.extend(load_sync());
    words.extend([word(0x34, 0), (7 << 24) | ((3 * 4) << 12) | (3 * 4)]);
    // Tile 0 descriptor: mask_s=2, mask_t=2 (4x4 repeat), tmem=0.
    words.extend([
        word(SET_TILE, (2 << 19) | (1 << 9)),
        (2 << 14) | (2 << 4),
    ]);
    words.extend(set_tile_size_words(0, 3 * 4, 3 * 4));

    // Load Tile 1 at TMEM word 16 (4x4 RGBA16).
    words.extend(set_texture_image(0, 2, 4, TEX1_ADDR));
    words.extend([word(SET_TILE, (2 << 19) | (1 << 9) | 16), 6 << 24]);
    words.extend(load_sync());
    words.extend([word(0x34, 0), (6 << 24) | ((3 * 4) << 12) | (3 * 4)]);
    // Tile 1 descriptor: mask_s=2, mask_t=2, tmem=16.
    words.extend([
        word(SET_TILE, (2 << 19) | (1 << 9) | 16),
        (1 << 24) | (2 << 14) | (2 << 4),
    ]);
    words.extend([
        word(0x32, 0),
        (1 << 24) | ((3 * 4) << 12) | (3 * 4),
    ]);

    words.extend([word(SET_COLOR_IMAGE, (2 << 19) | 31), guest.fb_addr]);
    words.extend(crate::wire_words::set_other_mode_bits(
        ONE_CYCLE,
        BILINEAR_HIGH | TEX_LOD_HIGH | (3 << 6) | (3 << 4),
        0,
    ));
    words.extend(COMBINE_TEXEL0);

    // Non-perspective angled floor triangle with max_level = 1 (`level` field in w0 bits 19..22):
    // At 2x scale (64x64 host px):
    //   ds/dx_guest = 1.0 texel/guest-px = 0.5 texel/host-px (minor)
    //   dt/dy_guest = 8.0 texels/guest-px = 4.0 texels/host-px (major)
    // In `decode_texture` (non-persp), `raw_s = coeff * 1.0`, so 1 texel = 32 S10.5 = 32 << 16.
    let tri = crate::wire_words::EdgeWords {
        lft: true,
        yh: crate::wire_words::line(0),
        ym: crate::wire_words::line(32),
        yl: crate::wire_words::line(32),
        xh: crate::wire_words::px(0),
        xm: crate::wire_words::px(32),
        xl: crate::wire_words::px(32),
        ..crate::wire_words::EdgeWords::zeroed()
    };
    let mut tri_words = tri.words(0, 0x0a);
    tri_words[0] |= 1 << 19; // max_level = 1 (Tile 0 + Tile 1)
    words.extend(tri_words);
    words.extend(crate::wire_words::coefficient_halves(
        [0, 0, 0, 0],
        [32 << 16, 0, 0, 0],
        [0, 256 << 16, 0, 0],
        [0, 256 << 16, 0, 0],
    ));
    guest.submit(words);

    let control = guest.backend.presentation_geometry_control();
    control.set_texture_filter(PresentationTextureFilter::Authentic);

    // AF Off: isotropic footprint = 4.0 -> coarse mip Tile 1 (Blue).
    control.set_anisotropy(PresentationAnisotropy::Off);
    let (_, af_off_1) = guest.present();
    let px_off = af_off_1.at(32, 32);
    assert!(
        px_off[2] > 200 && px_off[1] < 20,
        "AF Off on 8:1 oblique floor must select coarse blue mip, got {px_off:?}"
    );

    // Cycle 4x -> 8x -> 16x live mid-session without panics or leaks.
    control.set_anisotropy(PresentationAnisotropy::X4);
    let _ = guest.present();
    control.set_anisotropy(PresentationAnisotropy::X8);
    let (_, af_8x) = guest.present();
    control.set_anisotropy(PresentationAnisotropy::X16);
    let (_, af_16x) = guest.present();

    let px_8x = af_8x.at(32, 32);
    let px_16x = af_16x.at(32, 32);
    assert!(
        px_8x[1] > 200 && px_8x[2] < 20,
        "AF 8x on 8:1 oblique floor must select sharp green mip 0, got {px_8x:?}"
    );
    assert!(
        px_16x[1] > 200 && px_16x[2] < 20,
        "AF 16x on 8:1 oblique floor must select sharp green mip 0, got {px_16x:?}"
    );

    // Toggling back to Off matches baseline byte-for-byte.
    control.set_anisotropy(PresentationAnisotropy::Off);
    let (_, af_off_2) = guest.present();
    assert_eq!(
        af_off_2.rgba, af_off_1.rgba,
        "reverting AF to Off must restore exact baseline"
    );
}

/// 32-bit color output mode eliminates 5-bit RDP blender alpha-weight
/// stair-stepping on smooth gradients (skies, fog, translucent lighting layers)
/// and restores exact baseline when Off.
#[test]
fn color_32bit_mode_eliminates_5bit_blend_banding_and_restores_baseline() {
    // 64x16 target at 2x HD (128x32 host pixels). Clear to black, then draw a
    // full-screen translucent white triangle whose shade alpha ramps smoothly
    // from 0 to 255 across X (`FORCE_BL`, `IN * IN_A + MEM * (1 - IN_A)`).
    let mut guest = CustomGuest::new(64, 16, PresentationGeometryScale::X2);
    let mut words = Vec::new();
    words.extend([word(SET_COLOR_IMAGE, (2 << 19) | 63), guest.fb_addr]);
    words.extend(fill_cycle_other_mode(0));
    words.extend(set_fill_color(0x0001_0001));
    words.extend(fill_rectangle(0, 0, 63, 15));

    words.extend([word(SET_COLOR_IMAGE, (2 << 19) | 63), guest.fb_addr]);
    // Combine = SHADE color + SHADE alpha; blender = FORCE_BL translucent over black.
    words.extend(crate::wire_words::set_other_mode_bits(
        ONE_CYCLE,
        (3 << 6) | (3 << 4),
        TRANSLUCENT,
    ));
    // SHADE for RGB and SHADE for Alpha: low=0x00ffffff, high=0xfffdf279? Use SHADE(4):
    // In SetCombine: A=0(7), B=0(7), C=0(31), D=SHADE(4) -> RGB=SHADE, Alpha=SHADE.
    // Standard G_CC_SHADE = (0, 0, 0, SHADE, 0, 0, 0, SHADE) -> w0=0x3c_ff_ffff, w1=0xfffc_f279?
    // Verify via CombineParams: sub_a=15, sub_b=15, mul=31, add=4 (SHADE) in cycle 1.
    // Cycle1 RGB: a1=(w0>>5)&15=15, c1=w0&31=31, b1=(w1>>24)&15=15, d1=(w1>>6)&7=4
    // Cycle1 Alpha: aa1=(w1>>21)&7=7, ca1=(w1>>18)&7=7, ba1=(w1>>3)&7=7, da1=w1&7=4
    let shade_w0 = word(0x3c, 0x00ff_ffff);
    let shade_w1 = 0x0fff_f200 | (7 << 21) | (7 << 18) | (4 << 6) | (7 << 3) | 4;
    words.extend([shade_w0, shade_w1]);

    // Shaded triangle (opcode 0x0c) covering full 64x16: RGB=255, Alpha ramps 0..255 across 64px (dx = 4.0/px).
    let tri = crate::wire_words::EdgeWords {
        lft: true,
        yh: crate::wire_words::line(0),
        ym: crate::wire_words::line(16),
        yl: crate::wire_words::line(16),
        xh: crate::wire_words::px(0),
        xm: crate::wire_words::px(64),
        xl: crate::wire_words::px(64),
        ..crate::wire_words::EdgeWords::zeroed()
    };
    words.extend(tri.words(0, 0x0c));
    words.extend(crate::wire_words::coefficient_halves(
        [255 << 16, 255 << 16, 255 << 16, 0],
        [0, 0, 0, 4 << 16],
        [0, 0, 0, 0],
        [0, 0, 0, 0],
    ));
    guest.submit(words);

    let control = guest.backend.presentation_geometry_control();
    let count_unique_row = |img: &Image| -> usize {
        let mut set = std::collections::BTreeSet::new();
        for x in 0..img.width {
            set.insert(img.at(x, 16)[0]);
        }
        set.len()
    };

    // Off (exact baseline): 5-bit blend weight yields <= 33 distinct steps across 128 pixels.
    control.set_color_32bit(false);
    let (_, off_1) = guest.present();
    let off_levels = count_unique_row(&off_1);
    assert!(
        off_levels <= 34,
        "5-bit blend baseline must quantize to ~32 levels, got {off_levels}"
    );

    // On (32-bit color output): full float blend weight produces > 90 smooth steps!
    control.set_color_32bit(true);
    let (_, on) = guest.present();
    let on_levels = count_unique_row(&on);
    assert!(
        on_levels > off_levels * 2,
        "32-bit color output must dramatically increase smooth blend levels (off={off_levels}, on={on_levels})"
    );

    // Toggling back to Off matches baseline byte-for-byte.
    control.set_color_32bit(false);
    let (_, off_2) = guest.present();
    assert_eq!(off_2.rgba, off_1.rgba);
}

/// HD texture override sampler cache safely handles every
/// `(Anisotropy, TextureFilter)` combination on a real `wgpu::Device` —
/// including `Nearest + X16` (clamped safely to `1` per WebGPU validation) —
/// with zero GPU validation errors and clean runtime switching.
#[test]
fn hd_texture_override_sampler_cache_handles_all_aniso_and_filter_combos_without_errors() {
    use crate::texture_pack::{TextureHash, TexturePackConfig, TexturePackControl};
    use crate::{
        PresentationAnisotropy, PresentationFidelity, PresentationTextureFilter,
        TrianglePipelineDeviceOutcome, UninitializedTrianglePipeline,
    };

    let mut pipe = match pollster::block_on(
        UninitializedTrianglePipeline::new(crate::HeadlessBackend::default()).request(),
    )
    .expect("request headless pipeline")
    {
        TrianglePipelineDeviceOutcome::Ready(pipe) => pipe,
        TrianglePipelineDeviceOutcome::NoAdapter(no) => panic!("host GPU required: {no:?}"),
    };

    // Build a 4x4 RGBA16 TMEM tile and a matching HD override PNG in a temp dir.
    let mut tmem = crate::TmemGpuProjection {
        bytes: [0; 4096],
        validity_words: [u32::MAX; crate::tmem::TMEM_VALIDITY_WORDS],
    };
    let green16: u16 = (31 << 6) | 1;
    for row in 0..4usize {
        for col in 0..4usize {
            let off = row * 8 + col * 2;
            tmem.bytes[off..off + 2].copy_from_slice(&green16.to_be_bytes());
        }
    }
    let tile = crate::tmem::TileBindingParams {
        tmem_word_address: 0,
        line_words: 1,
        mask_s: 2,
        shift_s: 0,
        mode_s_mirror: 0,
        mode_s_clamp: 0,
        mask_t: 2,
        shift_t: 0,
        mode_t_mirror: 0,
        mode_t_clamp: 0,
        low_s: 0,
        low_t: 0,
        high_s: 3 * 4,
        high_t: 3 * 4,
        bound: 1,
        format: 0,
        pixel_size: 2,
        palette: 0,
        lut_mode: 0,
        reserved_zero: 0,
    };
    let (decoded, _) = crate::texture_pack::decode_tmem_tile(&tmem, tile).expect("decode tile");
    let hash = TextureHash::from_decoded(&decoded);

    let temp_root = std::env::temp_dir().join(format!(
        "fn64-hd-sampler-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp_root);
    let override_dir = temp_root.join("overrides");
    let dump_dir = temp_root.join("dumps");
    std::fs::create_dir_all(&override_dir).unwrap();
    let png_path = override_dir.join(format!("{hash}.png"));
    let rgba = [0u8, 128, 255, 255].repeat(8 * 8);
    let png_bytes = crate::texture_pack::encode_rgba8_png(8, 8, &rgba).unwrap();
    std::fs::write(&png_path, png_bytes).unwrap();

    let pack = TexturePackControl::default();
    let count = pack
        .configure(TexturePackConfig {
            override_dir,
            dump_dir,
            overrides_enabled: true,
            dump_enabled: false,
            rom_sha: None,
        })
        .unwrap();
    assert_eq!(count, 1);

    let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
    let key = crate::ColorTargetKey::try_new(
        layout.address(0x1000).unwrap(),
        crate::ColorTargetExtent::try_new(8, 8).unwrap(),
        crate::ColorTargetFormat::Rgba16,
    )
    .unwrap();
    let extent = crate::TriangleTargetExtent {
        width: 16,
        height: 16,
    };
    let v = |x, y, u, vv| crate::targets::RasterVertex {
        position: [x, y, 0.5, 1.0],
        uv: [u, vv],
        color: [1.0; 4],
    };
    let fixture = crate::targets::TriangleFixture {
        vertices: [v(0.0, 0.0, 0.0, 0.0), v(8.0, 0.0, 128.0, 0.0), v(0.0, 8.0, 0.0, 128.0)],
        raster_params: crate::TriangleRasterParams {
            resolution: [8.0, 8.0],
            screen_scale: [1.0, 1.0],
            screen_offset: [0.0, 0.0],
        },
        combine_params: crate::CombineParams::from_wire(0x00ff_ffff, 0xffff_f279),
        extent,
        tmem,
        tile_binding: tile,
        point_sampling: false,
        alpha_compare_mode: crate::AlphaCompare::None,
        blend_color: crate::Color4::from_wire(0),
        env_color: crate::Color4::from_wire(0),
        prim_color: crate::PrimColor::from_wire(0, 0),
        blend_params: crate::targets::ResolvedFragmentBlendParams {
            cycle_count: 1,
            cycle0: crate::ResolvedBlendCycle {
                p: crate::BlendColorInput::Combined,
                a: crate::BlendAlphaInput::Combined,
                m: crate::BlendColorInput::Combined,
                b: crate::BlendBInput::Zero,
            },
            cycle1: crate::ResolvedBlendCycle {
                p: crate::BlendColorInput::Combined,
                a: crate::BlendAlphaInput::Combined,
                m: crate::BlendColorInput::Combined,
                b: crate::BlendBInput::Zero,
            },
            blend_color: crate::Color4::from_wire(0),
            fog_color: crate::Color4::from_wire(0),
            reads_framebuffer_color: false,
        },
        depth_compare_enabled: false,
        depth_update_enabled: false,
        coverage_destination: crate::state::CoverageDestination::Full,
        image_read_enabled: false,
        force_blend: false,
        antialias_enabled: false,
        coverage_times_alpha: false,
        alpha_coverage_select: false,
        is_rect: false,
        sprite_filter: crate::PresentationSpriteFilter::Off,
    };

    // Prime async override load once.
    pipe.begin_geometry_span(key, extent, crate::targets::GeometrySpanSeed::Uniform([0; 4]));
    let _ = pipe
        .draw_presentation_resident_with_policy(
            &[fixture.clone()],
            PresentationMsaa::Off,
            Some(&pack),
            PresentationFidelity::default(),
            crate::vi_scanout::pass::ReadbackPolicy::SyncDiagnostic,
            |_, _| {},
        )
        .unwrap();
    pipe.reset_geometry_span();
    assert!(pack.wait_for_pending_overrides(std::time::Duration::from_secs(5)));

    // Exercise ALL 12 (Anisotropy x TextureFilter) combinations including
    // `Nearest + X16` (must clamp sampler anisotropy to 1 without wgpu error).
    for af in [
        PresentationAnisotropy::Off,
        PresentationAnisotropy::X4,
        PresentationAnisotropy::X8,
        PresentationAnisotropy::X16,
    ] {
        for tf in [
            PresentationTextureFilter::Authentic,
            PresentationTextureFilter::Nearest,
            PresentationTextureFilter::Bilinear,
        ] {
            let fidelity = PresentationFidelity {
                anisotropy: af,
                texture_filter: tf,
                color_32bit: false,
                geometry_precision: crate::PresentationGeometryPrecision::Standard,
            };
            pipe.begin_geometry_span(
                key,
                extent,
                crate::targets::GeometrySpanSeed::Uniform([0; 4]),
            );
            let raster = pipe
                .draw_presentation_resident_with_policy(
                    &[fixture.clone()],
                    PresentationMsaa::Off,
                    Some(&pack),
                    fidelity,
                    crate::vi_scanout::pass::ReadbackPolicy::SyncDiagnostic,
                    |_, _| {},
                )
                .unwrap_or_else(|err| panic!("draw failed for ({af:?}, {tf:?}): {err}"));
            pipe.reset_geometry_span();
            assert_eq!(
                raster.status,
                crate::targets::PresentationStatusCheck::Checked(None),
                "unexpected TMEM status failure for ({af:?}, {tf:?})"
            );
        }
    }
    assert!(
        pipe.poisoned().is_none(),
        "no wgpu uncaptured validation errors permitted across sampler toggles"
    );
    let _ = std::fs::remove_dir_all(&temp_root);
}

/// Community RT64 `.zip` (`autoPath: "rice"` paired `_rgb` + `_a`) and `.rtz`
/// (`rt64.json` + BC1 `.dds`) packs replace rendered pixels asynchronously off
/// the render thread, hit the GPU texture cache without re-decoding on
/// subsequent frames, restore byte-exact native 1x pixels when toggled off,
/// and never perturb guest TMEM/RDRAM bytes.
#[test]
fn community_rt64_zip_and_rtz_dds_replace_pixels_hit_gpu_cache_and_restore_on_toggle_off() {
    use crate::texture_pack::{
        compute_admitted_rt64_v5_hash, encode_rgba8_png, TexturePackConfig, TexturePackControl,
    };
    use crate::{
        PresentationFidelity, TrianglePipelineDeviceOutcome, UninitializedTrianglePipeline,
    };

    let mut pipe = match pollster::block_on(
        UninitializedTrianglePipeline::new(crate::HeadlessBackend::default()).request(),
    )
    .expect("request headless pipeline")
    {
        TrianglePipelineDeviceOutcome::Ready(pipe) => pipe,
        TrianglePipelineDeviceOutcome::NoAdapter(no) => panic!("host GPU required: {no:?}"),
    };

    // Synthetic 4x4 green RGBA16 TMEM tile.
    let mut tmem = crate::TmemGpuProjection {
        bytes: [0; 4096],
        validity_words: [u32::MAX; crate::tmem::TMEM_VALIDITY_WORDS],
    };
    let green16: u16 = (31 << 6) | 1;
    for row in 0..4usize {
        for col in 0..4usize {
            let off = row * 8 + col * 2;
            tmem.bytes[off..off + 2].copy_from_slice(&green16.to_be_bytes());
        }
    }
    let tmem_snapshot_before = tmem.bytes;
    let tile = crate::tmem::TileBindingParams {
        tmem_word_address: 0,
        line_words: 1,
        mask_s: 2,
        shift_s: 0,
        mode_s_mirror: 0,
        mode_s_clamp: 0,
        mask_t: 2,
        shift_t: 0,
        mode_t_mirror: 0,
        mode_t_clamp: 0,
        low_s: 0,
        low_t: 0,
        high_s: 3 * 4,
        high_t: 3 * 4,
        bound: 1,
        format: 0,
        pixel_size: 2,
        palette: 0,
        lut_mode: 0,
        reserved_zero: 0,
    };
    let rt64_hash = compute_admitted_rt64_v5_hash(&tmem, tile).expect("rt64 v5 hash");

    let temp_root = std::env::temp_dir().join(format!(
        "fn64-community-render-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp_root);
    std::fs::create_dir_all(&temp_root).unwrap();

    // Minimal Stored ZIP writer for clean-IP synthetic archives.
    let build_zip = |files: &[(&str, &[u8])]| -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data) in files {
            let off = out.len() as u32;
            let crc = crc32fast::hash(data);
            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&off.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        let cd_len = cd.len() as u32;
        out.extend_from_slice(&cd);
        let n = files.len() as u16;
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&cd_len.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    };

    // 1. RT64 .zip with `autoPath: "rice"` empty path joining paired _rgb.png + _a.png (magenta).
    let magenta_rgb = encode_rgba8_png(8, 8, &[255, 0, 255, 255].repeat(64)).unwrap();
    let opaque_a = encode_rgba8_png(8, 8, &[255, 255, 255, 255].repeat(64)).unwrap();
    let zip_json = format!(
        r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rice"}},"textures":[{{"hashes":{{"rt64":"{}","rice":"11223344#0#2"}},"path":""}}]}}"#,
        rt64_hash.to_hex()
    );
    let rt64_zip_path = temp_root.join("synth_rt64_autopath.zip");
    std::fs::write(
        &rt64_zip_path,
        build_zip(&[
            ("rt64.json", zip_json.as_bytes()),
            ("nested/SYNTH#11223344#0#2_rgb.png", &magenta_rgb),
            ("nested/SYNTH#11223344#0#2_a.png", &opaque_a),
        ]),
    )
    .unwrap();

    // 2. RT64 .rtz with `.png` -> `.dds` resolution + pure blue BC1 .dds.
    let mut dds_blue = Vec::with_capacity(136);
    dds_blue.extend_from_slice(b"DDS ");
    let mut hdr = [0u8; 124];
    hdr[0..4].copy_from_slice(&124u32.to_le_bytes());
    hdr[4..8].copy_from_slice(&0x1007u32.to_le_bytes());
    hdr[8..12].copy_from_slice(&4u32.to_le_bytes());
    hdr[12..16].copy_from_slice(&4u32.to_le_bytes());
    hdr[24..28].copy_from_slice(&1u32.to_le_bytes());
    hdr[72..76].copy_from_slice(&32u32.to_le_bytes());
    hdr[76..80].copy_from_slice(&4u32.to_le_bytes());
    hdr[80..84].copy_from_slice(b"DXT1");
    hdr[104..108].copy_from_slice(&0x1000u32.to_le_bytes());
    dds_blue.extend_from_slice(&hdr);
    let mut bc1_blue = [0u8; 8];
    bc1_blue[0..2].copy_from_slice(&0x001Fu16.to_le_bytes());
    bc1_blue[2..4].copy_from_slice(&0x0000u16.to_le_bytes());
    dds_blue.extend_from_slice(&bc1_blue);
    let rt64_json = format!(
        r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"}},"textures":[{{"hashes":{{"rt64":"{}"}},"path":"tex/blue.png"}}]}}"#,
        rt64_hash.to_hex()
    );
    let rtz_path = temp_root.join("synth_rt64.rtz");
    std::fs::write(
        &rtz_path,
        build_zip(&[
            ("rt64.json", rt64_json.as_bytes()),
            ("tex/blue.dds", &dds_blue),
        ]),
    )
    .unwrap();

    let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
    let key = crate::ColorTargetKey::try_new(
        layout.address(0x1000).unwrap(),
        crate::ColorTargetExtent::try_new(8, 8).unwrap(),
        crate::ColorTargetFormat::Rgba16,
    )
    .unwrap();
    let extent = crate::TriangleTargetExtent {
        width: 16,
        height: 16,
    };
    let v = |x, y, u, vv| crate::targets::RasterVertex {
        position: [x, y, 0.5, 1.0],
        uv: [u, vv],
        color: [1.0; 4],
    };
    let fixture = crate::targets::TriangleFixture {
        vertices: [
            v(0.0, 0.0, 0.0, 0.0),
            v(8.0, 0.0, 128.0, 0.0),
            v(0.0, 8.0, 0.0, 128.0),
        ],
        raster_params: crate::TriangleRasterParams {
            resolution: [8.0, 8.0],
            screen_scale: [1.0, 1.0],
            screen_offset: [0.0, 0.0],
        },
        combine_params: crate::CombineParams::from_wire(0x00ff_ffff, 0xffff_f279),
        extent,
        tmem,
        tile_binding: tile,
        point_sampling: false,
        alpha_compare_mode: crate::AlphaCompare::None,
        blend_color: crate::Color4::from_wire(0),
        env_color: crate::Color4::from_wire(0),
        prim_color: crate::PrimColor::from_wire(0, 0),
        blend_params: crate::targets::ResolvedFragmentBlendParams {
            cycle_count: 1,
            cycle0: crate::ResolvedBlendCycle {
                p: crate::BlendColorInput::Combined,
                a: crate::BlendAlphaInput::Combined,
                m: crate::BlendColorInput::Combined,
                b: crate::BlendBInput::Zero,
            },
            cycle1: crate::ResolvedBlendCycle {
                p: crate::BlendColorInput::Combined,
                a: crate::BlendAlphaInput::Combined,
                m: crate::BlendColorInput::Combined,
                b: crate::BlendBInput::Zero,
            },
            blend_color: crate::Color4::from_wire(0),
            fog_color: crate::Color4::from_wire(0),
            reads_framebuffer_color: false,
        },
        depth_compare_enabled: false,
        depth_update_enabled: false,
        coverage_destination: crate::state::CoverageDestination::Full,
        image_read_enabled: false,
        force_blend: false,
        antialias_enabled: false,
        coverage_times_alpha: false,
        alpha_coverage_select: false,
        is_rect: false,
        sprite_filter: crate::PresentationSpriteFilter::Off,
    };

    let mut render_once = |pack: Option<&TexturePackControl>| -> Vec<u8> {
        pipe.begin_geometry_span(
            key,
            extent,
            crate::targets::GeometrySpanSeed::Uniform([0; 4]),
        );
        let padded_bpr = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = pipe.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("community-pack-test-readback"),
            size: u64::from(padded_bpr) * u64::from(extent.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let raster = pipe
            .draw_presentation_resident_with_policy(
                &[fixture.clone()],
                PresentationMsaa::Off,
                pack,
                PresentationFidelity::default(),
                crate::vi_scanout::pass::ReadbackPolicy::SyncDiagnostic,
                |encoder, color| {
                    encoder.copy_texture_to_buffer(
                        color.as_image_copy(),
                        wgpu::TexelCopyBufferInfo {
                            buffer: &readback,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(padded_bpr),
                                rows_per_image: Some(extent.height),
                            },
                        },
                        color.size(),
                    );
                },
            )
            .expect("draw presentation");
        pipe.reset_geometry_span();
        assert_eq!(
            raster.status,
            crate::targets::PresentationStatusCheck::Checked(None)
        );
        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let timeout = pipe.poll_timeout();
        pipe.device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let mut rgba = Vec::with_capacity((extent.width * extent.height * 4) as usize);
        for row in 0..extent.height as usize {
            let start = row * padded_bpr as usize;
            rgba.extend_from_slice(&mapped[start..start + (extent.width as usize * 4)]);
        }
        drop(mapped);
        readback.unmap();
        rgba
    };

    // Pixel (2, 2) lies squarely inside the triangle.
    let sample_px = |buf: &[u8]| -> [u8; 4] {
        let off = (2 * 16 + 2) * 4;
        [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
    };

    // Baseline native 1x render (green).
    let baseline = render_once(None);
    let base_px = sample_px(&baseline);
    assert!(
        base_px[1] > 200 && base_px[0] < 20 && base_px[2] < 20,
        "expected native green, got {base_px:?}"
    );

    // Load RT64 .zip (autoPath: "rice" paired _rgb+_a magenta) -> async prime -> replaced pixels!
    let pack = TexturePackControl::default();
    assert_eq!(
        pack.configure(TexturePackConfig {
            override_dir: rt64_zip_path,
            dump_dir: temp_root.join("dumps"),
            overrides_enabled: true,
            dump_enabled: false,
            rom_sha: None,
        })
        .unwrap(),
        1
    );
    let _ = render_once(Some(&pack));
    assert!(pack.wait_for_pending_overrides(std::time::Duration::from_secs(5)));
    let zip_frame = render_once(Some(&pack));
    let zip_px = sample_px(&zip_frame);
    assert!(
        zip_px[0] > 200 && zip_px[1] < 20 && zip_px[2] > 200,
        "expected RT64 .zip magenta override, got {zip_px:?}"
    );
    // B5 regression: subsequent frames MUST hit the GPU texture cache and NEVER re-queue decodes!
    let decodes_after_upload = pack.loader_decode_count();
    assert_eq!(decodes_after_upload, 1);
    for _ in 0..8 {
        let repeat = render_once(Some(&pack));
        assert_eq!(sample_px(&repeat), zip_px);
    }
    assert!(pack.wait_for_pending_overrides(std::time::Duration::from_secs(5)));
    assert_eq!(
        pack.loader_decode_count(),
        decodes_after_upload,
        "resident GPU texture must not re-queue background decode jobs"
    );

    // Hot-swap to RT64 .rtz (.png -> .dds BC1 blue) -> async prime -> replaced pixels!
    let staged_rtz = pack.stage_override_dir(&rtz_path, None, false).unwrap();
    pack.commit_staged(staged_rtz).unwrap();
    let _ = render_once(Some(&pack));
    assert!(pack.wait_for_pending_overrides(std::time::Duration::from_secs(5)));
    let rtz_frame = render_once(Some(&pack));
    let rtz_px = sample_px(&rtz_frame);
    assert!(
        rtz_px[2] > 200 && rtz_px[0] < 20 && rtz_px[1] < 20,
        "expected RT64 .rtz BC1 DDS blue override, got {rtz_px:?}"
    );

    // Toggle overrides OFF -> exact byte-for-byte restoration to native 1x baseline!
    pack.set_overrides_enabled(false);
    let restored = render_once(Some(&pack));
    assert_eq!(
        restored, baseline,
        "toggling overrides off must restore exact native 1x rendered pixels"
    );

    // Guest TMEM bytes remain completely untouched.
    assert_eq!(fixture.tmem.bytes, tmem_snapshot_before);
    assert!(pipe.poisoned().is_none());
    let _ = std::fs::remove_dir_all(&temp_root);
}

/// High-precision HLE geometry (`Standard / Float Vertex + 32-bit Z`) preserves
/// sub-quarter-pixel float coordinates and 32-bit Z depth ordering on the 4x HD
/// host path while keeping guest RDRAM 100% bit-identical (zero simulation or
/// determinism drift).
#[test]
fn high_precision_hle_geometry_preserves_subpixel_xy_and_32bit_z_with_zero_sim_drift() {
    use crate::hle::KnownGraphicsUcode;
    use crate::PresentationGeometryPrecision;
    use fn64_render::{FrameStatus, OsTask, RenderBackend, RenderConfig, M_GFXTASK};
    use fn64_runtime::{
        rsp::RspMemorySnapshot, PhysicalRdramRead, RdramAddr, RdramViewMut, RspMemory, TvType,
        RSP_MEMORY_BANK_SIZE,
    };

    let width = 64u32;
    let height = 64u32;
    let fb_addr = 0x10000u32;
    let z_addr = 0x14000u32;
    let vp_addr = 0x1000u32;
    let mtx_addr = 0x1100u32;
    let vtx_addr = 0x1200u32;
    let dl_addr = 0x2000u32;

    let build_rdram = || -> Vec<u8> {
        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        let mut view = RdramViewMut::from_storage(&mut rdram);

        // Viewport for 64x64: sx=32 (128 q2), sy=32 (128 q2), sz=511,
        // tx=32 (128 q2), ty=32 (128 q2), tz=511.
        view.write_u16(RdramAddr::from_offset(vp_addr), 128);
        view.write_u16(RdramAddr::from_offset(vp_addr + 2), 128);
        view.write_u16(RdramAddr::from_offset(vp_addr + 4), 511);
        view.write_u16(RdramAddr::from_offset(vp_addr + 6), 0);
        view.write_u16(RdramAddr::from_offset(vp_addr + 8), 128);
        view.write_u16(RdramAddr::from_offset(vp_addr + 10), 128);
        view.write_u16(RdramAddr::from_offset(vp_addr + 12), 511);
        view.write_u16(RdramAddr::from_offset(vp_addr + 14), 0);

        // Real N64 perspective projection matrix (row-vector `clip = [x,y,z,1] * M`):
        //   clip_x = x, clip_y = y, clip_z = -z - 2, clip_w = -z
        //   ndc_z = 1 - 2/(-z) (classic hyperbolic perspective Z compression near far plane!).
        let mut m = [[0.0f32; 4]; 4];
        m[0][0] = 1.0;
        m[1][1] = 1.0;
        m[2][2] = -1.0;
        m[2][3] = -1.0;
        m[3][2] = -2.0;
        m[3][3] = 0.0;
        for (r, row) in m.iter().enumerate() {
            for (c, &val) in row.iter().enumerate() {
                let q = (val * 65536.0).round() as i32;
                view.write_u16(
                    RdramAddr::from_offset(mtx_addr + (r * 4 + c) as u32 * 2),
                    (q >> 16) as u16,
                );
                view.write_u16(
                    RdramAddr::from_offset(mtx_addr + 32 + (r * 4 + c) as u32 * 2),
                    (q & 0xffff) as u16,
                );
            }
        }

        // Two overlapping Z-buffered 3D perspective triangles at distant Z:
        //   Tri A (Green, drawn FIRST, z = -200 -> ndc_z = 0.99000):
        //     top edge y = 99 -> ndc_y = 99/200 = 0.495 -> screen_y = 32 - 0.495*32 = 16.16
        //     * Standard 11.2 Y snaps 16.16 -> 16.00 (4x host row 64.0 -> covers row 64!)
        //     * FloatVertex32BitZ preserves 16.16 (4x host row 64.64 -> row 64 uncovered, row 65 covered!)
        //   Tri B (Red, drawn SECOND, slightly further behind at z = -202 -> ndc_z = 0.99010):
        //     top edge y = 100 -> ndc_y = 100/202 = 0.49505 -> screen_y = 16.1584
        //     * In 32-bit float Z, Tri A strictly occludes Tri B -> center stays Green!
        let verts: [([i16; 3], [u8; 4]); 6] = [
            ([-100, 99, -200], [0, 255, 0, 255]),
            ([100, 99, -200], [0, 255, 0, 255]),
            ([0, -100, -200], [0, 255, 0, 255]),
            ([-101, 100, -202], [255, 0, 0, 255]),
            ([101, 100, -202], [255, 0, 0, 255]),
            ([0, -101, -202], [255, 0, 0, 255]),
        ];
        for (i, (pos, col)) in verts.iter().enumerate() {
            let off = vtx_addr + i as u32 * 16;
            view.write_u16(RdramAddr::from_offset(off), pos[0] as u16);
            view.write_u16(RdramAddr::from_offset(off + 2), pos[1] as u16);
            view.write_u16(RdramAddr::from_offset(off + 4), pos[2] as u16);
            view.write_u8(RdramAddr::from_offset(off + 12), col[0]);
            view.write_u8(RdramAddr::from_offset(off + 13), col[1]);
            view.write_u8(RdramAddr::from_offset(off + 14), col[2]);
            view.write_u8(RdramAddr::from_offset(off + 15), col[3]);
        }

        let mut cmds: Vec<(u32, u32)> = Vec::new();
        // Scissor 64x64
        cmds.push((0xed_000000, ((width * 4) << 12) | (height * 4)));
        // Clear Z buffer to 0xfffc
        cmds.push(((0xffu32 << 24) | (2 << 19) | (width - 1), z_addr));
        cmds.push(((0xefu32 << 24) | (3 << 20), 0)); // Fill cycle
        cmds.push((0xf7u32 << 24, 0xfffc_fffc));
        cmds.push((
            (0xf6u32 << 24) | (((width - 1) * 4) << 12) | ((height - 1) * 4),
            0,
        ));
        // Clear color buffer to black (0x0001)
        cmds.push(((0xffu32 << 24) | (2 << 19) | (width - 1), fb_addr));
        cmds.push((0xf7u32 << 24, 0x0001_0001));
        cmds.push((
            (0xf6u32 << 24) | (((width - 1) * 4) << 12) | ((height - 1) * 4),
            0,
        ));
        // Bind Z image & 1-cycle Z_CMP | Z_UPD | SHADE
        cmds.push((0xfeu32 << 24, z_addr));
        cmds.push((0xefu32 << 24, Z_COMPARE_UPDATE));
        // G_SETCOMBINE = SHADE
        let shade_w0 = 0xfc_ff_ffffu32;
        let shade_w1 = 0x0fff_f200 | (7 << 21) | (7 << 18) | (4 << 6) | (7 << 3) | 4;
        cmds.push((shade_w0, shade_w1));
        // Viewport, projection matrix, geometry mode ZBUFFER | SHADE
        cmds.push(((0xdcu32 << 24) | (1u32 << 19) | 0x08, vp_addr));
        cmds.push(((0xdau32 << 24) | (63u32 << 16) | 0x06, mtx_addr));
        cmds.push(((0xd9u32 << 24) | 0x00ff_ffff, 0x0000_0005));
        // Load 6 vertices, draw Tri A (nearer Green) then Tri B (further Red)
        cmds.push(((0x01u32 << 24) | (6u32 << 12) | 12, vtx_addr));
        cmds.push(((0x05u32 << 24) | (0 << 16) | (2 << 8) | 4, 0));
        cmds.push(((0x05u32 << 24) | (6 << 16) | (8 << 8) | 10, 0));
        cmds.push((0xe9u32 << 24, 0)); // G_RDPFULLSYNC
        cmds.push((0xdfu32 << 24, 0)); // G_ENDDL
        for (i, (w0, w1)) in cmds.iter().enumerate() {
            view.write_u32(RdramAddr::from_offset(dl_addr + i as u32 * 8), *w0);
            view.write_u32(RdramAddr::from_offset(dl_addr + i as u32 * 8 + 4), *w1);
        }
        rdram
    };

    let imem_bytes = [0x5au8; RSP_MEMORY_BANK_SIZE];
    let make_backend = |precision: PresentationGeometryPrecision| {
        let (mut backend, _session) = WgpuBackend::try_new().unwrap();
        let _ = backend.create(&RenderConfig {
            width,
            height,
            tv_type: TvType::Ntsc,
        });
        backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);
        backend.enable_presented_post_vi_field_delivery().unwrap();
        let ctrl = backend.presentation_geometry_control();
        ctrl.set_msaa(PresentationMsaa::Off);
        ctrl.set_scale(Some(PresentationGeometryScale::X4));
        ctrl.set_geometry_precision(precision);
        backend
    };

    let task = OsTask {
        task_type: M_GFXTASK,
        flags: 0,
        ucode_boot: 0,
        ucode_boot_size: 0,
        ucode: 0,
        ucode_size: RSP_MEMORY_BANK_SIZE as u32,
        ucode_data: 0,
        ucode_data_size: 0,
        dram_stack: 0,
        dram_stack_size: 0,
        output_buff: 0,
        output_buff_size: 0,
        data_ptr: dl_addr,
        data_size: 0,
    };

    let present_4x = |backend: &mut WgpuBackend, rdram: &[u8]| -> Image {
        let mut words = [0u32; ViScanoutRegisters::WORD_COUNT];
        words[0] = 0x0202;
        words[1] = fb_addr;
        words[2] = width;
        words[9] = width;
        words[10] = height * 2;
        words[12] = 1024;
        words[13] = 1024;
        backend
            .present(PresentRequest::live(
                ViPresentation {
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                    ..Default::default()
                },
                PhysicalRdramRead::from_storage(rdram),
            ))
            .unwrap();
        let PresentedPostViFieldAvailability::Ready(native) =
            backend.take_presented_post_vi_field()
        else {
            panic!("native field delivered");
        };
        let field = backend
            .presentation_geometry_control()
            .wait_for_field(
                &native,
                backend.diagnostic_wait_timeout(Duration::from_secs(10)),
            )
            .unwrap();
        let high = field.presentation_geometry().expect("4x HD HLE field");
        Image {
            width: high.width(),
            height: high.height(),
            rgba: high.rgba8().to_vec(),
        }
    };

    let mut rsp_std = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        imem_bytes,
        1,
    ));
    let mut rsp_hp = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        imem_bytes,
        1,
    ));
    let mut rdram_std = build_rdram();
    let mut rdram_hp = build_rdram();

    let mut backend_std = make_backend(PresentationGeometryPrecision::Standard);
    let mut backend_hp = make_backend(PresentationGeometryPrecision::FloatVertex32BitZ);

    // Enable motion capture on `backend_std` only so both render via the HLE
    // host replay path and isolate `Standard` vs `FloatVertex32BitZ` directly!
    backend_std
        .presentation_geometry_control()
        .set_motion_capture_enabled(true);

    let s_std = backend_std
        .process_task(&mut rdram_std, &mut rsp_std, &task, 0)
        .unwrap();
    let s_hp = backend_hp
        .process_task(&mut rdram_hp, &mut rsp_hp, &task, 0)
        .unwrap();
    assert_eq!(s_std, FrameStatus::Complete);
    assert_eq!(s_hp, FrameStatus::Complete);

    // 1. ZERO simulation / determinism drift: guest RDRAM bytes MUST be 100% bit-identical!
    assert_eq!(
        rdram_std, rdram_hp,
        "High-Precision HLE Geometry must NEVER alter a single byte of guest RDRAM"
    );

    // 2. Host 4x HD output:
    //    - Interior (x=128, y=100): Tri A (Green, z=32700/32768) cleanly occludes Tri B (Red, z=32702/32768).
    //    - Sub-quarter-pixel top edge at host row y=64 (guest y=16.125):
    //      * Standard (11.2 quantized to y=16.00 -> host row 64.0) covers row 64 (Green)!
    //      * FloatVertex32BitZ (exact y=16.15625 -> host row 64.625) leaves row 64 center (64.5) Black
    //        and starts covering at row 65 (65.5 > 64.625 -> Green)!
    let img_std = present_4x(&mut backend_std, &rdram_std);
    let img_hp = present_4x(&mut backend_hp, &rdram_hp);

    assert_eq!(img_hp.at(128, 100), [0, 255, 0], "closer 32-bit Z triangle must win");
    assert_eq!(
        img_std.at(128, 64),
        [0, 255, 0],
        "Standard 11.2 quantized Y=16.00 covers host row 64"
    );
    assert_eq!(
        img_hp.at(128, 64),
        [0, 0, 0],
        "FloatVertex32BitZ preserves sub-quarter-pixel Y=16.15625 (row 64 center 64.5 uncovered)"
    );
    assert_eq!(
        img_hp.at(128, 65),
        [0, 255, 0],
        "FloatVertex32BitZ covers row 65 cleanly below Y=16.15625"
    );

    // 3. Runtime toggle back to Standard on the live backend works without panic.
    let ctrl = backend_hp.presentation_geometry_control();
    ctrl.set_motion_capture_enabled(true);
    ctrl.set_geometry_precision(PresentationGeometryPrecision::Standard);
    let mut rdram_toggled = build_rdram();
    assert_eq!(
        backend_hp
            .process_task(&mut rdram_toggled, &mut rsp_hp, &task, 1)
            .unwrap(),
        FrameStatus::Complete
    );
    let img_toggled = present_4x(&mut backend_hp, &rdram_toggled);
    assert_eq!(
        img_toggled.rgba, img_std.rgba,
        "runtime toggle back to Standard must match Standard baseline bit-for-bit"
    );
}

/// End-to-end production `WgpuBackend` + `PresentationGeometryControl` test:
/// toggling `Off -> Smart2d -> Off` mid-session leaves guest RDRAM and 1x VI
/// scanout byte-identical, restores bit-identical 4x `Off` output, and smooths
/// a 2D diagonal `TextureRectangle` cleanly through `host_replay_fragment_wgsl`.
#[test]
fn smart_2d_runtime_toggle_smooths_2d_texrect_and_preserves_native_and_rdram() {
    use crate::PresentationSpriteFilter;

    const TEX_ADDR: u32 = 0x2000;
    const WHITE_5551: u16 = 0xffff;
    const BLACK_5551: u16 = 0x0001;
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];
    let (w, h) = (16u32, 16u32);
    let mut guest = CustomGuest::new(w, h, PresentationGeometryScale::X4);
    let control = guest.backend.presentation_geometry_control();
    control.set_msaa(PresentationMsaa::Off);

    for ty in 0..8u32 {
        for tx in 0..8u32 {
            let texel = if tx + ty <= 7 { WHITE_5551 } else { BLACK_5551 };
            let off = (TEX_ADDR + (ty * 8 + tx) * 2) as usize;
            guest.memory[off..off + 2].copy_from_slice(&texel.to_be_bytes());
        }
    }

    let build_words = |fb_addr: u32| {
        let mut words = Vec::new();
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), fb_addr]);
        words.extend(fill_cycle_other_mode(0));
        words.extend(set_fill_color(0x0001_0001));
        words.extend(fill_rectangle(0, 0, w - 1, h - 1));

        words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
        words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
        words.extend(load_sync());
        words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
        words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), (1 << 19) | (1 << 9)]);
        words.extend(set_tile_size_words(0, 7 * 4, 7 * 4));

        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), fb_addr]);
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            (3 << 6) | (3 << 4),
            0,
        ));
        words.extend(COMBINE_TEXEL0);
        // Point-sampled 8x8 TextureRectangle at [0..8)x[0..8).
        words.extend([
            word(0x24, ((8 * 4) << 12) | (8 * 4)),
            0,
            0,
            (1024u32 << 16) | 1024u32,
        ]);
        words
    };

    let render_mode = |guest: &mut CustomGuest, mode: PresentationSpriteFilter| {
        guest
            .backend
            .presentation_geometry_control()
            .set_sprite_filter(mode);
        let words = build_words(guest.fb_addr);
        guest.submit(words);
        let (native, high) = guest.present();
        let fb = guest.memory
            [guest.fb_addr as usize..guest.fb_addr as usize + (w * h * 2) as usize]
            .to_vec();
        (fb, native, high)
    };

    let (fb_off_a, native_off_a, high_off_a) = render_mode(&mut guest, PresentationSpriteFilter::Off);
    let (fb_smart, native_smart, high_smart) =
        render_mode(&mut guest, PresentationSpriteFilter::Smart2d);
    let (fb_off_b, native_off_b, high_off_b) = render_mode(&mut guest, PresentationSpriteFilter::Off);

    assert_eq!(fb_smart, fb_off_a, "Smart2d must not alter guest RDRAM");
    assert_eq!(fb_off_b, fb_off_a, "Off toggle must not alter guest RDRAM");
    assert_eq!(
        native_smart.rgba, native_off_a.rgba,
        "Smart2d must not alter native 1x VI scanout"
    );
    assert_eq!(
        native_off_b.rgba, native_off_a.rgba,
        "Off toggle must not alter native 1x VI scanout"
    );
    assert_eq!(
        high_off_b.rgba, high_off_a.rgba,
        "toggling Smart2d -> Off must restore bit-identical 4x Original output"
    );

    // On texel (3,4) at 4x (block x=12..16, y=16..20), Off keeps a solid white
    // block while Smart2d cleanly anti-aliases the diagonal corner.
    assert_eq!(high_off_a.at(15, 19), [255, 255, 255]);
    assert_eq!(high_smart.at(14, 18), [255, 255, 255]);
    assert_eq!(high_smart.at(15, 19), [0, 0, 0]);
    let mid_a = high_smart.at(15, 18);
    let mid_b = high_smart.at(14, 19);
    assert!(
        mid_a[0] > 40 && mid_a[0] < 220 && mid_a == mid_b,
        "host-replay Smart2d diagonal midpoints must anti-alias symmetrically: {mid_a:?} vs {mid_b:?}"
    );
}

/// Regression guard for upscaled `RawTriangle` draws backed by a clamped tile
/// with one trailing neighbor-overlap row beyond the 1x hardware-sampled span.
///
/// A two-row tiled quad loads 9 rows (`0..=8`) per tile so the interior seam
/// between row 0 and row 1 filters smoothly across the boundary. On row 1
/// (`yh=15.25, yl=24.0`), the trailing row 8 holds out-of-image bright-white
/// RDRAM bytes. At 1x hardware resolution the last covered scanline `y=23`
/// evaluates `t_rel = 6.92 < 7.0`, never reading row 8. At 2x and 4x without
/// trailing-edge clamping, subpixel centers inside `y=23` extrapolate into
/// `t_rel in (7.0, 7.9)` and paint a bright horizontal band along the bottom
/// edge while row 0's interior seam (`yl=15.25`) genuinely reads row 8 at 1x.
#[test]
fn upscaled_clamped_triangle_does_not_bleed_unreached_trailing_tile_row_at_2x_and_4x() {
    const TEX_ADDR: u32 = 0x4000;
    const DARK_BROWN_5551: u16 = 0x1885; // ~(24, 16, 16)
    const SEAM_BLUE_5551: u16 = 0x003f; // ~(0, 0, 255) distinct interior row 0 of tile 1
    const GARBAGE_WHITE_5551: u16 = 0xffff; // bright white past end of image
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];
    const BILINEAR_HIGH: u32 = 2 << 12;

    let (w, h) = (32u32, 32u32);
    // 8-wide x 17-row RGBA16 image in RDRAM:
    //   rows 0..=7:  dark brown (tile 0 interior)
    //   row  8:      seam blue  (tile 0 overlap row 8 AND tile 1 row 0)
    //   rows 9..=15: dark brown (tile 1 interior)
    //   row  16:     bright white garbage (tile 1 overlap row 8, past image end)
    let fill_tex_row = |mem: &mut [u8], row: u32, color: u16| {
        for col in 0..8u32 {
            let off = (TEX_ADDR + (row * 8 + col) * 2) as usize;
            mem[off..off + 2].copy_from_slice(&color.to_be_bytes());
        }
    };

    let build_quad = |yh_q: i16, yl_q: i16, t_yfloor: f64, dt_dy: f64| -> Vec<u32> {
        // Upper-left + lower-right axis-aligned quad [4..28] x [yh..yl].
        let dx_per_y = (24.0 / (f64::from(yl_q - yh_q) * 0.25) * 65536.0) as i32;
        let top_left = crate::wire_words::EdgeWords {
            lft: true,
            yh: yh_q,
            ym: yh_q,
            yl: yl_q,
            xh: crate::wire_words::px(4),
            dxhdy: 0,
            xm: crate::wire_words::px(28),
            dxmdy: -dx_per_y,
            xl: crate::wire_words::px(28),
            dxldy: -dx_per_y,
            ..crate::wire_words::EdgeWords::zeroed()
        };
        let mut t0 = top_left.words(0, 0x0a).to_vec();
        t0.extend(crate::wire_words::coefficient_halves(
            [0, (t_yfloor * 16.0 * 65536.0) as i32, 16_384 << 16, 0],
            [0, 0, 0, 0],
            [0, (dt_dy * 16.0 * 65536.0) as i32, 0, 0],
            [0, (dt_dy * 16.0 * 65536.0) as i32, 0, 0],
        ));
        let bot_right = crate::wire_words::EdgeWords {
            lft: false,
            yh: yh_q,
            ym: yl_q,
            yl: yl_q,
            xh: crate::wire_words::px(28),
            dxhdy: 0,
            xm: crate::wire_words::px(28),
            dxmdy: -dx_per_y,
            xl: crate::wire_words::px(4),
            dxldy: 0,
            ..crate::wire_words::EdgeWords::zeroed()
        };
        let mut t1 = bot_right.words(0, 0x0a).to_vec();
        t1.extend(crate::wire_words::coefficient_halves(
            [0, (t_yfloor * 16.0 * 65536.0) as i32, 16_384 << 16, 0],
            [0, 0, 0, 0],
            [0, (dt_dy * 16.0 * 65536.0) as i32, 0, 0],
            [0, (dt_dy * 16.0 * 65536.0) as i32, 0, 0],
        ));
        let mut out = Vec::with_capacity(t0.len() + t1.len());
        out.extend(t0);
        out.extend(t1);
        out
    };

    for scale in [PresentationGeometryScale::X2, PresentationGeometryScale::X4] {
        for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
            let mut guest = CustomGuest::new(w, h, scale);
            guest.backend.presentation_geometry_control().set_msaa(msaa);
            for row in 0..8u32 {
                fill_tex_row(&mut guest.memory, row, DARK_BROWN_5551);
            }
            fill_tex_row(&mut guest.memory, 8, SEAM_BLUE_5551);
            for row in 9..16u32 {
                fill_tex_row(&mut guest.memory, row, DARK_BROWN_5551);
            }
            fill_tex_row(&mut guest.memory, 16, GARBAGE_WHITE_5551);

            let mut words = Vec::new();
            words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), guest.fb_addr]);
            words.extend(fill_cycle_other_mode(0));
            words.extend(set_fill_color(0x0001_0001));
            words.extend(fill_rectangle(0, 0, w - 1, h - 1));
            words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
            words.extend(crate::wire_words::set_other_mode_bits(
                ONE_CYCLE,
                crate::wire_words::OTHER_MODE_TEXTURE_PERSPECTIVE
                    | BILINEAR_HIGH
                    | (3 << 6)
                    | (3 << 4),
                0,
            ));
            words.extend(COMBINE_TEXEL0);

            // Tile 0: rows 0..=8 (9 rows, line_words=2 for 8 RGBA16 texels), mask=0 implicit clamp.
            // Drawn over y in [7.5, 15.5] (dt/dy = 1.0 -> y=15.0 evaluates t=7.5, touching row 8,
            // and 15.25 < 15.5 stays strictly inside Tile 0 at both 2x and 4x).
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
            words.extend(load_sync());
            words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (8 * 4)]);
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 0]);
            words.extend(set_tile_size_words(0, 7 * 4, 8 * 4));
            words.extend(build_quad(7 * 4 + 2, 15 * 4 + 2, -0.5, 1.0));

            // Tile 1: rows 8..=16 (9 rows, row 16 = bright white garbage), mask=0 implicit clamp.
            // Drawn over y in [16.25, 24.0] covering t in [8.0, 15.97]:
            //   y_floor = 16 -> t(16.0) = 7.742, dt/dy = 7.97 / 7.75 = 1.0284
            //   y = 23.0 (last 1x scanline): t = 14.941 -> t_rel = 6.941 < 7.0 (rows 6 & 7 only)
            //   y = 23.875 (4x bottom subpixel): t = 15.841 -> t_rel = 7.841 (would bleed 84% white!)
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
            words.extend(load_sync());
            words.extend([
                word(0x34, 8 * 4),
                (7 << 24) | ((7 * 4) << 12) | (16 * 4),
            ]);
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 0]);
            words.extend([
                word(0x32, 8 * 4),
                ((7 * 4) << 12) | (16 * 4),
            ]);
            words.extend(build_quad(16 * 4 + 1, 24 * 4, 7.742, 7.97 / 7.75));

            guest.submit(words);
            let (native, high) = guest.present();
            let s = high.width / w;

            // 1) Native 1x bottom row (y=23) is dark brown (no white bleed).
            let native_bot = native.at(16, 23);
            assert!(
                native_bot[0] < 48 && native_bot[1] < 48 && native_bot[2] < 48,
                "1x baseline at bottom edge must be dark brown, got {native_bot:?}"
            );

            // 2) Upscaled 2x/4x bottom row (y=23*s .. 24*s) must stay clean dark brown
            //    with zero bright-white bleed across all subpixels.
            for y in (23 * s)..(24 * s) {
                for x in (6 * s)..(26 * s) {
                    let px = high.at(x, y);
                    assert!(
                        px[0] < 48 && px[1] < 48 && px[2] < 48,
                        "{scale:?}/{msaa:?} trailing-row white bleed at ({x},{y}): got {px:?}"
                    );
                }
            }

            // 3) Interior overlap seam at tile 0's bottom (y=15.0..15.25 -> subpixel 15*s)
            //    must STILL read tile 0's valid overlap row 8 (SEAM_BLUE_5551)!
            let seam_px = high.at(16 * s, 15 * s);
            assert!(
                seam_px[2] > 150 && seam_px[0] < 48,
                "{scale:?}/{msaa:?} interior overlap seam must preserve valid row 8 blue: got {seam_px:?}"
            );
        }
    }
}

/// Differential GPU regression test verifying that all 9 specialized color-only
/// host replay pipelines (`SolidOpaque`, `SolidDepthOnly`, `SingleTileOpaqueFast`,
/// `SingleTileBlendFast`, `OpaqueFast`, `OpaqueSprite`, `BlendFast`, `DiscardFast`,
/// `Full`) and batched `TextureRectangle` quads execute on the GPU and produce
/// bit-identical output to the full status-checked `fs_host` path at both
/// MSAA Off and 4x MSAA.
#[test]
fn host_replay_fast_variants_and_rect_batching_match_status_path_on_gpu() {
    const TEX_ADDR: u32 = 0x4000;
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];
    const COMBINE_TEXEL0_PRIM_ALPHA: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f67b];
    const COMBINE_PRIM: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffd_f6db];
    const BILINEAR_HIGH: u32 = 2 << 12;
    const RED_5551: u16 = 0xf801;
    const GREEN_5551: u16 = 0x07c1;
    const CLEAR_5551: u16 = 0x0000;
    const YELLOW_FILL: u32 = 0xffc1_ffc1;

    let (w, h) = (32u32, 32u32);
    let build_scene = |fb_addr: u32, z_addr: u32, bind_mip1: bool| -> Vec<u32> {
        let mut words = Vec::new();
        // Clear Z to far (0xfffc) and color to blue [0, 0, 255] (folded uniform seed).
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), z_addr]);
        words.extend(fill_cycle_other_mode(0));
        words.extend(set_fill_color(0xfffc_fffc));
        words.extend(fill_rectangle(0, 0, w - 1, h - 1));
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), fb_addr]);
        words.extend(set_fill_color(0x003f_003f));
        words.extend(fill_rectangle(0, 0, w - 1, h - 1));

        // 1) Non-full-screen color FillRectangle (`SolidOpaque`) at [0..8, 0..8] -> yellow.
        words.extend(set_fill_color(YELLOW_FILL));
        words.extend(fill_rectangle(0, 0, 7, 7));

        // 2) Non-full-screen Z FillRectangle (`SolidDepthOnly`) at [8..16, 0..8] -> Z = 0,
        //    then a farther red Z-compared triangle (Z = 0x4000) across [8..16, 0..8]
        //    which must be occluded so color stays blue [0, 0, 255].
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), z_addr]);
        words.extend(set_fill_color(0x0000_0000));
        words.extend(fill_rectangle(8, 0, 15, 7));
        words.extend([word(0x3e, 0), z_addr]);
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), fb_addr]);
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            0,
            Z_COMPARE_UPDATE,
        ));
        words.extend(COMBINE_PRIM);
        words.extend(set_prim_color(0, 0, 0xff00_00ff));
        let mut z_probe = crate::wire_words::EdgeWords {
            lft: true,
            yh: crate::wire_words::line(0),
            ym: crate::wire_words::line(4),
            yl: crate::wire_words::line(8),
            xh: crate::wire_words::px(8),
            xm: crate::wire_words::px(16),
            xl: crate::wire_words::px(16),
            ..crate::wire_words::EdgeWords::zeroed()
        }
        .words(0, 0x09)
        .to_vec();
        z_probe.extend([0x4000u32 << 16, 0, 0, 0]);
        words.extend(z_probe);

        // Load an 8x8 RGBA16 checkerboard into TMEM tile 0.
        words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
        words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
        words.extend(load_sync());
        words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
        words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 0]);
        words.extend(set_tile_size_words(0, 7 * 4, 7 * 4));
        if bind_mip1 {
            // Bind tile 1 so `needs_status_check() == false` (fast color-only variants).
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 1 << 24]);
            words.extend(set_tile_size_words(1, 7 * 4, 7 * 4));
        }
        words.extend(COMBINE_TEXEL0);

        // 3) Opaque bilinear TextureRectangle (`SingleTileOpaqueFast` + 2-tri rect batch) at [16..24, 0..8].
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            BILINEAR_HIGH,
            0,
        ));
        words.extend([
            word(0x24, ((24 * 4) << 12) | (8 * 4)),
            (16 * 4) << 12,
            0,
            (0x0400 << 16) | 0x0400,
        ]);

        // 4) Translucent bilinear TextureRectangle (`SingleTileBlendFast`) at [24..32, 0..8].
        //    Use `COMBINE_PRIM` with 50% red alpha (0x80) over blue background.
        words.extend(COMBINE_PRIM);
        words.extend(set_prim_color(0, 0, 0xff00_0080));
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            BILINEAR_HIGH,
            TRANSLUCENT,
        ));
        words.extend([
            word(0x24, ((32 * 4) << 12) | (8 * 4)),
            (24 * 4) << 12,
            0,
            (0x0400 << 16) | 0x0400,
        ]);
        words.extend(COMBINE_TEXEL0);

        // 5) Opaque point-sampled COPY TextureRectangle (`OpaqueSprite` under EdgeSmooth) at [0..12, 8..16].
        words.extend(crate::wire_words::set_other_mode_bits(2, 0, 0));
        words.extend([
            word(0x24, ((11 * 4) << 12) | (15 * 4)),
            8 * 4,
            0,
            (0x1000 << 16) | 0x0400,
        ]);

        // 6) Point-sampled cutout TextureRectangle (`Full` color-only under EdgeSmooth) at [12..24, 8..16].
        words.extend([word(0x39, 0), 0x0000_0080]);
        words.extend(crate::wire_words::set_other_mode_bits(ONE_CYCLE, 0, 1));
        words.extend([
            word(0x24, ((24 * 4) << 12) | (16 * 4)),
            ((12 * 4) << 12) | (8 * 4),
            0,
            (0x0200 << 16) | 0x0200,
        ]);

        // 7) Alpha-compare cutout bilinear TextureRectangle (`DiscardFast`) at [0..12, 16..28].
        //    Square 12x12 bounds keep the internal quad diagonal symmetric so
        //    4x MSAA centroid derivatives do not depend on coarse-vs-fine
        //    `dpdx`/`dpdy` backend selection.
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            BILINEAR_HIGH,
            1,
        ));
        words.extend([
            word(0x24, ((12 * 4) << 12) | (28 * 4)),
            16 * 4,
            0,
            (0x0200 << 16) | 0x0200,
        ]);

        // 8) Magnified opaque LOD triangle (`OpaqueFast`, `level = 1`, `footprint < 1.0` -> tile 0).
        //    When `bind_mip1 == false`, tile 1 is unbound so `needs_status_check()`
        //    forces the full `fs_host` reference path without changing any sampled pixel.
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            (1 << 16) | BILINEAR_HIGH,
            0,
        ));
        let mut lod_opaque = crate::wire_words::EdgeWords {
            lft: true,
            level: 1,
            yh: crate::wire_words::line(16),
            ym: crate::wire_words::line(20),
            yl: crate::wire_words::line(24),
            xh: crate::wire_words::px(16),
            xm: crate::wire_words::px(24),
            xl: crate::wire_words::px(24),
            ..crate::wire_words::EdgeWords::zeroed()
        }
        .words(0, 0x0a)
        .to_vec();
        lod_opaque.extend(crate::wire_words::coefficient_halves(
            [1 << 21, 0, 16_384 << 16, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
        ));
        words.extend(lod_opaque);

        // 9) Magnified translucent LOD triangle (`BlendFast`, `level = 1`, texel0 RGB at 50% prim alpha over blue).
        words.extend(COMBINE_TEXEL0_PRIM_ALPHA);
        words.extend(set_prim_color(0, 0, 0x0000_0080));
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            (1 << 16) | BILINEAR_HIGH,
            TRANSLUCENT,
        ));
        let mut lod_blend = crate::wire_words::EdgeWords {
            lft: true,
            level: 1,
            yh: crate::wire_words::line(16),
            ym: crate::wire_words::line(20),
            yl: crate::wire_words::line(24),
            xh: crate::wire_words::px(24),
            xm: crate::wire_words::px(32),
            xl: crate::wire_words::px(32),
            ..crate::wire_words::EdgeWords::zeroed()
        }
        .words(0, 0x0a)
        .to_vec();
        lod_blend.extend(crate::wire_words::coefficient_halves(
            [1 << 21, 0, 16_384 << 16, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
        ));
        words.extend(lod_blend);
        words
    };

    let run = |bind_mip1: bool, msaa: PresentationMsaa| {
        let mut guest = CustomGuest::new(w, h, PresentationGeometryScale::X4);
        // Use a test-unique color target address so parallel `cargo test`
        // threads never collide on the recorded variant mask.
        guest.fb_addr = 0x0007_1000;
        guest
            .backend
            .presentation_geometry_control()
            .set_msaa(msaa);
        guest
            .backend
            .presentation_geometry_control()
            .set_sprite_filter(PresentationSpriteFilter::EdgeSmooth);
        for row in 0..8u32 {
            for col in 0..8u32 {
                let color = if (row + col) % 3 == 0 {
                    CLEAR_5551
                } else if (row + col) % 2 == 0 {
                    RED_5551
                } else {
                    GREEN_5551
                };
                let off = (TEX_ADDR + (row * 8 + col) * 2) as usize;
                guest.memory[off..off + 2].copy_from_slice(&color.to_be_bytes());
            }
        }
        let words = build_scene(guest.fb_addr, guest.z_addr, bind_mip1);
        let _ = crate::targets::take_recorded_host_color_variants_mask(guest.fb_addr);
        guest.submit(words);
        let img = guest.present().1;
        let variants_mask =
            crate::targets::take_recorded_host_color_variants_mask(guest.fb_addr);
        (img, variants_mask)
    };

    for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
        let (fast_img, fast_mask) = run(true, msaa);
        let (full_img, full_mask) = run(false, msaa);
        assert_eq!(
            fast_mask,
            crate::targets::HostColorVariant::ALL_MASK,
            "fast color-only replay ({msaa:?}) must execute all 9 HostColorVariant pipelines (got mask {fast_mask:#x})"
        );
        assert_eq!(
            full_mask, 0,
            "status-checked reference replay ({msaa:?}) must use fs_host, not color-only variants"
        );
        assert_eq!(
            fast_img.rgba, full_img.rgba,
            "all 9 specialized color-only host replay variants must match fs_host bit-for-bit ({msaa:?})"
        );

        // Independent covered-pixel witnesses for every region:
        // 1) SolidOpaque [0..32, 0..32]: yellow [255, 255, 0].
        assert_eq!(fast_img.at(16, 16), [255, 255, 0], "SolidOpaque witness");
        // 2) SolidDepthOnly [32..64, 0..32]: occluded farther red -> stays blue [0, 0, 255].
        assert_eq!(fast_img.at(48, 16), [0, 0, 255], "SolidDepthOnly witness");
        // 3) SingleTileOpaqueFast [64..96, 0..32]: painted non-blue checkerboard.
        assert_ne!(fast_img.at(80, 16), [0, 0, 255], "SingleTileOpaqueFast witness");
        // 4) SingleTileBlendFast [96..128, 0..32]: 50% red blended over blue.
        let blend_single = fast_img.at(112, 16);
        assert!(
            blend_single[0] > 80 && blend_single[2] > 80,
            "SingleTileBlendFast witness must blend red over blue: {blend_single:?}"
        );
        // 5) OpaqueSprite [0..48, 32..64]: painted non-blue COPY sprite.
        assert_ne!(fast_img.at(24, 48), [0, 0, 255], "OpaqueSprite witness");
        let img = &fast_img;
        // 6) Full color-only cutout sprite [48..96, 32..64]: contains both painted & discarded blue pixels.
        let full_has_paint = (48..96)
            .flat_map(|x| (32..64).map(move |y| img.at(x, y)))
            .any(|p| p != [0, 0, 255]);
        let full_has_discard = (48..96)
            .flat_map(|x| (32..64).map(move |y| img.at(x, y)))
            .any(|p| p == [0, 0, 255]);
        assert!(full_has_paint && full_has_discard, "Full cutout witness");
        // 7) DiscardFast [0..48, 64..112]: contains both painted & discarded blue pixels.
        let disc_has_paint = (0..48)
            .flat_map(|x| (64..112).map(move |y| img.at(x, y)))
            .any(|p| p != [0, 0, 255]);
        let disc_has_discard = (0..48)
            .flat_map(|x| (64..112).map(move |y| img.at(x, y)))
            .any(|p| p == [0, 0, 255]);
        assert!(disc_has_paint && disc_has_discard, "DiscardFast witness");
        // 8) OpaqueFast LOD triangle [64..96, 64..96]: solid green texel (1, 0) -> [0, 255, 0].
        assert_eq!(fast_img.at(76, 80), [0, 255, 0], "OpaqueFast LOD witness");
        // 9) BlendFast LOD triangle [96..128, 64..96]: 50% green blended over blue.
        let blend_lod = fast_img.at(108, 80);
        assert!(
            blend_lod[1] > 80 && blend_lod[2] > 80,
            "BlendFast LOD witness must blend green over blue: {blend_lod:?}"
        );
        // Unpainted background witness.
        assert_eq!(fast_img.at(4, 124), [0, 0, 255], "background witness");
    }
}

/// Regression test for `#1504` R3: with `hd_texture_params.enabled != 0u`
/// (mipmapped RGBA8 HD texture pack override), point-sampled `EdgeSmooth`
/// `ALPHA_COMPARE` cutout quads (`Full`), opaque `COPY` quads (`OpaqueSprite`),
/// and bilinear quads (`SingleTileOpaqueFast`) must replace the TMEM sentinel,
/// discard transparent pixels cleanly, and match the status-checked `fs_host`
/// path bit-for-bit at both MSAA Off and 4× MSAA.
#[test]
fn hd_texture_override_edge_smooth_alpha_cutout_matches_status_path_at_4x_msaa() {
    use crate::texture_pack::{encode_rgba8_png, TextureHash, TexturePackConfig};

    const TEX_ADDR: u32 = 0x4000;
    const COMBINE_TEXEL0: [u32; 2] = [word(0x3c, 0x00ff_ffff), 0xfffc_f279];
    const BILINEAR_HIGH: u32 = 2 << 12;
    const MAGENTA_5551: u16 = 0xf83f;
    const BLUE_FILL: u32 = 0x003f_003f;

    let (w, h) = (32u32, 32u32);

    // Compute the exact TextureHash for the 8x8 solid-magenta RGBA16 tile so
    // the texture pack overrides it with a 32x32 HD RGBA8 ring with a smooth
    // anti-aliased alpha edge crossing 0.5 (exercising `ALPHA_COMPARE` discard).
    let mut tmem = crate::TmemGpuProjection {
        bytes: [0; 4096],
        validity_words: [u32::MAX; crate::tmem::TMEM_VALIDITY_WORDS],
    };
    for row in 0..8usize {
        for col in 0..8usize {
            let off = row * 16 + col * 2;
            tmem.bytes[off..off + 2].copy_from_slice(&MAGENTA_5551.to_be_bytes());
        }
    }
    let tile = crate::tmem::TileBindingParams {
        tmem_word_address: 0,
        line_words: 2,
        mask_s: 0,
        shift_s: 0,
        mode_s_mirror: 0,
        mode_s_clamp: 0,
        mask_t: 0,
        shift_t: 0,
        mode_t_mirror: 0,
        mode_t_clamp: 0,
        low_s: 0,
        low_t: 0,
        high_s: 7 * 4,
        high_t: 7 * 4,
        bound: 1,
        format: 0,
        pixel_size: 2,
        palette: 0,
        lut_mode: 0,
        reserved_zero: 0,
    };
    let (decoded, _) = crate::texture_pack::decode_tmem_tile(&tmem, tile).expect("decode tile");
    let hash = TextureHash::from_decoded(&decoded);

    let temp_root = std::env::temp_dir().join(format!(
        "fn64-hd-edge-cutout-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp_root);
    let override_dir = temp_root.join("overrides");
    let dump_dir = temp_root.join("dumps");
    std::fs::create_dir_all(&override_dir).unwrap();

    let mut hd_rgba = vec![0u8; 32 * 32 * 4];
    for y in 0..32usize {
        for x in 0..32usize {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            // Smooth ring: opaque orange-gold on [5..12], transparent hole < 5 & outside > 12.
            let alpha_f = if dist < 6.0 {
                ((dist - 4.0) / 2.0).clamp(0.0, 1.0)
            } else {
                ((13.0 - dist) / 2.0).clamp(0.0, 1.0)
            };
            let off = (y * 32 + x) * 4;
            hd_rgba[off] = 240;
            hd_rgba[off + 1] = (100 + y * 4) as u8;
            hd_rgba[off + 2] = 20;
            hd_rgba[off + 3] = (alpha_f * 255.0).round() as u8;
        }
    }
    let png_bytes = encode_rgba8_png(32, 32, &hd_rgba).unwrap();
    std::fs::write(override_dir.join(format!("{hash}.png")), png_bytes).unwrap();

    let build_scene = |fb_addr: u32, z_addr: u32, bind_mip1: bool| -> Vec<u32> {
        let mut words = Vec::new();
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), z_addr]);
        words.extend(fill_cycle_other_mode(0));
        words.extend(set_fill_color(0xfffc_fffc));
        words.extend(fill_rectangle(0, 0, w - 1, h - 1));
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), fb_addr]);
        words.extend(set_fill_color(BLUE_FILL));
        words.extend(fill_rectangle(0, 0, w - 1, h - 1));
        words.extend([word(0x3e, 0), z_addr]);
        words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (w - 1)), fb_addr]);

        words.extend(set_texture_image(0, 2, 8, TEX_ADDR));
        words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 7 << 24]);
        words.extend(load_sync());
        words.extend([word(0x34, 0), (7 << 24) | ((7 * 4) << 12) | (7 * 4)]);
        words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 0]);
        words.extend(set_tile_size_words(0, 7 * 4, 7 * 4));
        if bind_mip1 {
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), 1 << 24]);
            words.extend(set_tile_size_words(1, 7 * 4, 7 * 4));
        }
        // Bind tiles 2 and 3 to the same 8x8 TMEM image for 2-cycle TEXEL1 sampling
        // without affecting whether tile 1 is bound for `lod_tri` (`level = 1`).
        for tile in [2u32, 3] {
            words.extend([word(SET_TILE, (2 << 19) | (2 << 9)), tile << 24]);
            words.extend(set_tile_size_words(tile, 7 * 4, 7 * 4));
        }
        words.extend(COMBINE_TEXEL0);
        words.extend([word(0x39, 0), 0x0000_0080]); // alpha compare threshold 0.5

        // 1) Point-sampled ALPHA_COMPARE cutout quad (`Full` under EdgeSmooth) at [0..16, 0..16].
        words.extend(crate::wire_words::set_other_mode_bits(ONE_CYCLE, 0, 1));
        words.extend([
            word(0x24, ((16 * 4) << 12) | (16 * 4)),
            0,
            0,
            (0x0200 << 16) | 0x0200,
        ]);

        // 2) Point-sampled opaque COPY quad (`OpaqueSprite` under EdgeSmooth) at [16..24, 0..8].
        words.extend(crate::wire_words::set_other_mode_bits(2, 0, 0));
        words.extend([
            word(0x24, ((23 * 4) << 12) | (7 * 4)),
            (16 * 4) << 12,
            0,
            (0x1000 << 16) | 0x0400,
        ]);

        // 3) Bilinear quad (`SingleTileOpaqueFast`) at [0..16, 16..32].
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            BILINEAR_HIGH,
            0,
        ));
        words.extend([
            word(0x24, ((16 * 4) << 12) | (32 * 4)),
            16 * 4,
            0,
            (0x0200 << 16) | 0x0200,
        ]);

        // 4) 2-cycle TEXEL1 quad (`host_texel1` with Authentic fast path) at [16..24, 8..16].
        let combine_two_cycle_texel1 = crate::wire_words::set_combine(
            0x00ff_ffff,
            (15 << 28)
                | (15 << 24)
                | (7 << 21)
                | (7 << 18)
                | (2 << 15)
                | (7 << 12)
                | (2 << 9)
                | (7 << 3),
        );
        words.extend(combine_two_cycle_texel1);
        words.extend(crate::wire_words::set_other_mode_bits(
            TWO_CYCLE,
            BILINEAR_HIGH,
            0,
        ));
        words.extend([
            word(0x24, ((24 * 4) << 12) | (16 * 4)),
            (2 << 24) | ((16 * 4) << 12) | (8 * 4),
            0,
            (0x0400 << 16) | 0x0400,
        ]);
        words.extend(COMBINE_TEXEL0);

        // 5) Magnified LOD triangle (`level = 1`) to toggle `needs_status_check` when tile 1 is unbound.
        words.extend(crate::wire_words::set_other_mode_bits(
            ONE_CYCLE,
            (1 << 16) | BILINEAR_HIGH,
            0,
        ));
        let mut lod_tri = crate::wire_words::EdgeWords {
            lft: true,
            level: 1,
            yh: crate::wire_words::line(16),
            ym: crate::wire_words::line(20),
            yl: crate::wire_words::line(24),
            xh: crate::wire_words::px(20),
            xm: crate::wire_words::px(28),
            xl: crate::wire_words::px(28),
            ..crate::wire_words::EdgeWords::zeroed()
        }
        .words(0, 0x0a)
        .to_vec();
        lod_tri.extend(crate::wire_words::coefficient_halves(
            [1 << 21, 0, 16_384 << 16, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
        ));
        words.extend(lod_tri);
        words
    };

    let run = |bind_mip1: bool, msaa: PresentationMsaa| -> (Image, u32) {
        let mut guest = CustomGuest::new(w, h, PresentationGeometryScale::X4);
        // Use a test-unique color target address so parallel tests never
        // collide on the recorded variant mask.
        guest.fb_addr = 0x0007_2000;
        let control = guest.backend.presentation_geometry_control();
        control.set_msaa(msaa);
        control.set_sprite_filter(PresentationSpriteFilter::EdgeSmooth);
        let loaded = control
            .configure_texture_pack(TexturePackConfig {
                override_dir: override_dir.clone(),
                dump_dir: dump_dir.clone(),
                overrides_enabled: true,
                dump_enabled: false,
                rom_sha: None,
            })
            .unwrap();
        assert_eq!(loaded, 1);
        assert!(control
            .texture_pack()
            .wait_for_boot_staging(Duration::from_secs(5)));

        for texel in 0..(8 * 8usize) {
            let off = TEX_ADDR as usize + texel * 2;
            guest.memory[off..off + 2].copy_from_slice(&MAGENTA_5551.to_be_bytes());
        }
        let words = build_scene(guest.fb_addr, guest.z_addr, bind_mip1);
        guest.submit(words.clone());
        // First present triggers async PNG decode, which bumps scene_epoch on
        // completion and may legitimately return `Err(Superseded)`.
        match guest.try_present() {
            Ok(_) | Err(fn64_render::PresentationGeometryUnavailable::Superseded) => {}
            Err(other) => panic!(
                "unexpected prime-pass refusal: {other:?} (diagnostic={:?})",
                control.last_fallback_diagnostic()
            ),
        }
        assert!(control
            .texture_pack()
            .wait_for_pending_overrides(Duration::from_secs(5)));
        assert!(
            control.texture_pack().loader_decode_count() >= 1,
            "HD texture override PNG must have been decoded before the verified pass"
        );
        let _ = crate::targets::take_recorded_host_color_variants_mask(guest.fb_addr);
        guest.submit(words);
        let img = guest.present().1;
        let variants_mask =
            crate::targets::take_recorded_host_color_variants_mask(guest.fb_addr);
        (img, variants_mask)
    };

    for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
        let (fast_img, fast_mask) = run(true, msaa);
        let (status_img, status_mask) = run(false, msaa);
        assert_ne!(
            fast_mask, 0,
            "HD-overridden fast replay ({msaa:?}) must execute color-only host variants"
        );
        assert_eq!(
            status_mask, 0,
            "HD-overridden status replay ({msaa:?}) must execute fs_host"
        );
        assert_eq!(
            fast_img.rgba, status_img.rgba,
            "HD-overridden EdgeSmooth cutout/COPY/bilinear/TEXEL1 replay must match fs_host bit-for-bit ({msaa:?})"
        );
        // Center of the transparent ring hole [0..64, 0..64] at (32, 32) must
        // discard to blue background, while the ring body at (32, 16) must show
        // the orange-gold HD override (never the magenta TMEM sentinel).
        assert_eq!(
            fast_img.at(32, 32),
            [0, 0, 255],
            "HD override alpha-cutout hole must discard to blue ({msaa:?})"
        );
        let ring_px = fast_img.at(32, 16);
        assert!(
            ring_px[0] > 200 && ring_px[1] > 100 && ring_px[2] < 60,
            "HD override cutout ring must render orange-gold (not magenta TMEM sentinel): got {ring_px:?} ({msaa:?})"
        );
        // COPY (`OpaqueSprite`) at [64..96, 0..32] and bilinear (`SingleTileOpaqueFast`)
        // at [0..64, 64..128] must also render the orange-gold HD override.
        let copy_px = fast_img.at(80, 8);
        assert!(
            copy_px[0] > 200 && copy_px[1] > 100 && copy_px[2] < 60,
            "HD override COPY ring must render orange-gold: got {copy_px:?} ({msaa:?})"
        );
        let bilin_px = fast_img.at(32, 80);
        assert!(
            bilin_px[0] > 200 && bilin_px[1] > 100 && bilin_px[2] < 60,
            "HD override bilinear ring must render orange-gold: got {bilin_px:?} ({msaa:?})"
        );
        // 2-cycle TEXEL1 at [64..96, 32..64] reads TMEM tile 3 (magenta) directly.
        assert_eq!(
            fast_img.at(80, 40),
            [255, 0, 255],
            "2-cycle TEXEL1 path must sample TMEM tile 3 cleanly ({msaa:?})"
        );
        let img = &fast_img;
        let no_magenta = (0..64)
            .flat_map(|y| (0..64).map(move |x| img.at(x, y)))
            .all(|[r, g, b]| !(r > 200 && g < 30 && b > 200));
        assert!(no_magenta, "HD override must never leak magenta TMEM sentinel ({msaa:?})");
    }

    let _ = std::fs::remove_dir_all(&temp_root);
}
