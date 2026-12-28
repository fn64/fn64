//! End-to-end evidence for the host-resolution replay: guest packets go
//! through planning, execution and publication, a VI field is presented, and
//! the high-resolution image that field receives is checked against geometry
//! worked out from the packet's own coefficients.

use super::*;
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
            .wait_for_field(&native, std::time::Duration::from_secs(10))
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
            .wait_for_field(&native, std::time::Duration::from_secs(10))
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

    fn present(&mut self) -> (Image, Image) {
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
            .wait_for_field(&native, std::time::Duration::from_secs(10))
            .unwrap();
        let high = field.presentation_geometry().expect("a replayed field");
        let high_img = Image {
            width: high.width(),
            height: high.height(),
            rgba: high.rgba8().to_vec(),
        };
        (native_img, high_img)
    }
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
