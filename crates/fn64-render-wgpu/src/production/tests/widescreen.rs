//! End-to-end unit and headless wgpu GPU verification tests for True 16:9 / 21:9
//! Widescreen 3D (#1258):
//!
//! - `4:3 Classic` is 100% bit-identical to baseline (guest RDRAM + host GPU output).
//! - `16:9 Wide` and `21:9 Ultra` widen perspective 3D triangles cleanly into the
//!   extended left/right side regions while keeping orthographic 2D triangles and
//!   HUD `FillRectangle` overlays unstretched and centered in the 4:3 safe area.
//! - Pure orthographic/2D scenes and LLE/unadmitted-IMEM scenes fall back
//!   gracefully to 4:3 without stretching or glitches.
//! - Live runtime switching `4:3 -> 16:9 -> 21:9 -> 4:3` produces zero panics,
//!   zero leaked targets, and zero guest RDRAM / simulation digest changes.

use fn64_render::{DpFullSyncStatus, FrameStatus, OsTask, RenderBackend, RenderConfig, M_GFXTASK};
#[cfg(feature = "host-gpu-tests")]
use fn64_render::{
    PresentRequest, PresentedPostViField, PresentedPostViFieldAvailability, ViPresentation,
    ViScanoutRegisters, ViScanoutState,
};
#[cfg(feature = "host-gpu-tests")]
use fn64_runtime::PhysicalRdramRead;
use fn64_runtime::{
    rsp::RspMemorySnapshot, RdramAddr, RdramViewMut, RspMemory, TvType, RSP_MEMORY_BANK_SIZE,
};
use sha2::{Digest, Sha256};

use crate::hle::KnownGraphicsUcode;
use crate::production::WgpuBackend;
use crate::PresentationWidescreenMode;
#[cfg(feature = "host-gpu-tests")]
use crate::{PresentationGeometryScale, PresentationMsaa};

const FB_ADDR: u32 = 0x0001_0000;
const Z_ADDR: u32 = 0x0004_0000;
const DL_ADDR: u32 = 0x0008_0000;
const VP_ADDR: u32 = 0x0008_2000;
const MTX_PERSP_ADDR: u32 = 0x0008_2100;
const MTX_ORTHO_ADDR: u32 = 0x0008_2140;
const MTX_ID_ADDR: u32 = 0x0008_2180;
const VTX_PERSP_ADDR: u32 = 0x0008_2200;
const VTX_ORTHO_ADDR: u32 = 0x0008_2400;
const TEX_HUD_ADDR: u32 = 0x0008_3000;

fn make_task(dl_addr: u32) -> OsTask {
    OsTask {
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
    }
}

fn write_n64_mtx(rdram: &mut [u8], addr: u32, m: [[f32; 4]; 4]) {
    let mut view = RdramViewMut::from_storage(rdram);
    for (r, row) in m.iter().enumerate() {
        for (c, &cell) in row.iter().enumerate() {
            let fixed = (f64::from(cell) * 65536.0).round() as i32;
            let int_part = ((fixed >> 16) as i16) as u16;
            let frac_part = (fixed & 0xffff) as u16;
            let elem = (r * 4 + c) as u32;
            view.write_u16(RdramAddr::from_offset(addr + elem * 2), int_part);
            view.write_u16(RdramAddr::from_offset(addr + 32 + elem * 2), frac_part);
        }
    }
}

fn write_viewport(rdram: &mut [u8], addr: u32, w: u16, h: u16) {
    let mut view = RdramViewMut::from_storage(rdram);
    // Vp_t: vscale[4] (10.2), vtrans[4] (10.2)
    let sx = (w * 2) as i16 as u16;
    let sy = (h * 2) as i16 as u16;
    let sz = 511u16;
    view.write_u16(RdramAddr::from_offset(addr), sx);
    view.write_u16(RdramAddr::from_offset(addr + 2), sy);
    view.write_u16(RdramAddr::from_offset(addr + 4), sz);
    view.write_u16(RdramAddr::from_offset(addr + 6), 0);
    view.write_u16(RdramAddr::from_offset(addr + 8), sx);
    view.write_u16(RdramAddr::from_offset(addr + 10), sy);
    view.write_u16(RdramAddr::from_offset(addr + 12), sz);
    view.write_u16(RdramAddr::from_offset(addr + 14), 0);
}

fn write_vtx(rdram: &mut [u8], addr: u32, xyz: [i16; 3], rgba: [u8; 4]) {
    let mut view = RdramViewMut::from_storage(rdram);
    view.write_u16(RdramAddr::from_offset(addr), xyz[0] as u16);
    view.write_u16(RdramAddr::from_offset(addr + 2), xyz[1] as u16);
    view.write_u16(RdramAddr::from_offset(addr + 4), xyz[2] as u16);
    view.write_u16(RdramAddr::from_offset(addr + 6), 0);
    view.write_u16(RdramAddr::from_offset(addr + 8), 0);
    view.write_u16(RdramAddr::from_offset(addr + 10), 0);
    view.write_u8(RdramAddr::from_offset(addr + 12), rgba[0]);
    view.write_u8(RdramAddr::from_offset(addr + 13), rgba[1]);
    view.write_u8(RdramAddr::from_offset(addr + 14), rgba[2]);
    view.write_u8(RdramAddr::from_offset(addr + 15), rgba[3]);
}

fn pack_rgba5551(r: u8, g: u8, b: u8, a: bool) -> u16 {
    ((u16::from(r >> 3)) << 11)
        | ((u16::from(g >> 3)) << 6)
        | ((u16::from(b >> 3)) << 1)
        | u16::from(a)
}

fn push_cmd(dl: &mut Vec<(u32, u32)>, w0: u32, w1: u32) {
    dl.push((w0, w1));
}

/// Write a synthetic F3DEX2 display list into `rdram`:
/// - Full-screen Z clear + dark-navy Color clear (`[0, 0, 32, 255]`)
/// - When `include_perspective_3d` is true:
///   - Genuine 3D perspective projection (`m[2][3] = -1, m[3][3] = 0`)
///   - Center red 3D triangle (`ndc_x in [-0.25, +0.25]`)
///   - Extended 16:9 right-wing green 3D triangle (`ndc_x in [1.08, 1.28]`,
///     trivially rejected by guest 4:3 FRUSTRATIO_1!)
///   - Extended 21:9 far-left-wing cyan 3D triangle (`ndc_x in [-1.68, -1.42]`,
///     trivially rejected by both 4:3 AND 16:9!)
/// - Orthographic 2D HUD projection (`guOrtho`, `m[2][3] = 0, m[3][3] = 1`):
///   - Bright yellow 32x32 square HUD box at guest `[16, 48) x [16, 48)`
/// - 2D `FillRectangle` HUD bar (magenta) at guest `[240, 288) x [200, 216)`
fn write_widescreen_test_scene(rdram: &mut [u8], include_perspective_3d: bool) {
    write_viewport(rdram, VP_ADDR, 320, 240);

    // Pure N64 row-vector perspective matrix:
    // At z = -100, clip.w = +100, clip.x = x, clip.y = y -> ndc_x = x / 100, ndc_y = y / 100.
    let persp_row = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, -1.0, -1.0],
        [0.0, 0.0, -2.0, 0.0],
    ];
    write_n64_mtx(rdram, MTX_PERSP_ADDR, persp_row);

    // Orthographic 2D projection mapping guest [0, 320] x [0, 240] directly to NDC:
    // ndc_x = x * (2/320) - 1, ndc_y = 1 - y * (2/240), clip.w = 1.
    let ortho_row = [
        [2.0 / 320.0, 0.0, 0.0, 0.0],
        [0.0, -2.0 / 240.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, 0.0],
        [-1.0, 1.0, 0.0, 1.0],
    ];
    write_n64_mtx(rdram, MTX_ORTHO_ADDR, ortho_row);

    let identity_row = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    write_n64_mtx(rdram, MTX_ID_ADDR, identity_row);

    // 9 perspective vertices at z = -100 (w = 100):
    // Tri 0 (center red): ndc_x in [-0.25, +0.25], ndc_y in [-0.25, +0.25]
    let red = [248, 0, 0, 255];
    write_vtx(rdram, VTX_PERSP_ADDR, [0, 25, -100], red);
    write_vtx(rdram, VTX_PERSP_ADDR + 16, [-25, -25, -100], red);
    write_vtx(rdram, VTX_PERSP_ADDR + 32, [25, -25, -100], red);

    // Tri 1 (16:9 right-wing green): ndc_x in [1.08, 1.28], ndc_y in [-0.25, +0.25]
    let green = [0, 248, 0, 255];
    write_vtx(rdram, VTX_PERSP_ADDR + 48, [118, 25, -100], green);
    write_vtx(rdram, VTX_PERSP_ADDR + 64, [108, -25, -100], green);
    write_vtx(rdram, VTX_PERSP_ADDR + 80, [128, -25, -100], green);

    // Tri 2 (21:9 far-left-wing cyan): ndc_x in [-1.68, -1.42], ndc_y in [-0.25, +0.25]
    let cyan = [0, 248, 248, 255];
    write_vtx(rdram, VTX_PERSP_ADDR + 96, [-155, 25, -100], cyan);
    write_vtx(rdram, VTX_PERSP_ADDR + 112, [-168, -25, -100], cyan);
    write_vtx(rdram, VTX_PERSP_ADDR + 128, [-142, -25, -100], cyan);

    // 4 orthographic 2D HUD vertices forming an exact 32x32 square at [16, 48) x [16, 48):
    let yellow = [248, 248, 0, 255];
    write_vtx(rdram, VTX_ORTHO_ADDR, [16, 16, 0], yellow);
    write_vtx(rdram, VTX_ORTHO_ADDR + 16, [16, 48, 0], yellow);
    write_vtx(rdram, VTX_ORTHO_ADDR + 32, [48, 48, 0], yellow);
    write_vtx(rdram, VTX_ORTHO_ADDR + 48, [48, 16, 0], yellow);

    // 16x16 solid bright-blue RGBA16 texture for the G_TEXRECT HUD sprite at [64, 80) x [16, 32).
    let tex_blue = pack_rgba5551(32, 128, 248, true);
    {
        let mut view = RdramViewMut::from_storage(rdram);
        for i in 0..(16u32 * 16) {
            view.write_u16(RdramAddr::from_offset(TEX_HUD_ADDR + i * 2), tex_blue);
        }
    }

    let mut dl: Vec<(u32, u32)> = Vec::new();
    // SetScissor [0, 0]..[320, 240]
    push_cmd(&mut dl, 0xed << 24, ((320 * 4) << 12) | (240 * 4));
    // SetOtherMode: CycleType::Fill (3 << 20), other_mode_l = 0
    push_cmd(&mut dl, (0xef << 24) | (3 << 20), 0);
    // Clear Z buffer
    push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, Z_ADDR);
    push_cmd(&mut dl, 0xf7 << 24, 0xfffc_fffc);
    push_cmd(&mut dl, (0xf6 << 24) | ((319 * 4) << 12) | (239 * 4), 0);
    // Clear color buffer to dark navy [0, 0, 32, 255]
    let navy = pack_rgba5551(0, 0, 32, true);
    let navy_pair = (u32::from(navy) << 16) | u32::from(navy);
    push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, FB_ADDR);
    push_cmd(&mut dl, 0xfe << 24, Z_ADDR);
    push_cmd(&mut dl, 0xf7 << 24, navy_pair);
    push_cmd(&mut dl, (0xf6 << 24) | ((319 * 4) << 12) | (239 * 4), 0);

    // Load viewport (F3DEX2 G_MOVEMEM 0xdc, idx=0x08, len=(16/8-1)=1)
    push_cmd(&mut dl, (0xdc << 24) | (1 << 19) | 0x08, VP_ADDR);
    // Switch to 1-cycle shaded opaque rendering (G_CC_SHADE)
    // Combine SHADE: a=0,b=0,c=0,d=SHADE(4) for color & alpha
    // G_CC_SHADE = (0, 0, 0, SHADE, 0, 0, 0, SHADE) -> w0 = 0x00ff_ffff, w1 = 0xfffc_f279?
    // Compute exact N64 SetCombine bits for (0,0,0,SHADE, 0,0,0,SHADE) in cycle 0 & 1:
    // color: a=15(0), b=15(0), c=31(0), d=4(SHADE); alpha: a=7(0), b=7(0), c=7(0), d=4(SHADE).
    let combine_w0: u32 =
        (0xfc << 24) | (15 << 20) | (31 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 31;
    let combine_w1: u32 = (15 << 28)
        | (15 << 24)
        | (7 << 21)
        | (7 << 18)
        | (4 << 15)
        | (4 << 12)
        | (7 << 9)
        | (4 << 6)
        | (4 << 3)
        | 4;
    push_cmd(&mut dl, combine_w0, combine_w1);
    // SetOtherMode: 1-cycle (0 << 20), perspective texture off, opaque RM_OPA_SURF (0x0044_2078 -> no Z)
    push_cmd(&mut dl, 0xef << 24, 0x0040_0000);
    // G_GEOMETRYMODE: clear all, set G_SHADE (0x0000_0004) | G_SHADING_SMOOTH (0x0020_0000)
    push_cmd(&mut dl, 0xd9 << 24, 0x0020_0004);
    // Load identity modelview (F3DEX2 G_MTX 0xda: params ^ 1 -> MV=0, LOAD=2, NOPUSH=0 => wire = 0x03)
    push_cmd(&mut dl, (0xda << 24) | 0x03, MTX_ID_ADDR);

    if include_perspective_3d {
        // Load perspective projection (PROJ=4, LOAD=2, NOPUSH=0 -> params=6 -> wire = 6 ^ 1 = 0x07)
        push_cmd(&mut dl, (0xda << 24) | 0x07, MTX_PERSP_ADDR);
        // Load 9 vertices into slots 0..9 (F3DEX2 G_VTX 0x01: count=9, v_end=9 -> w0 = 0x0100_9012)
        push_cmd(&mut dl, (0x01 << 24) | (9 << 12) | (9 * 2), VTX_PERSP_ADDR);
        // Draw Tri 0 (center red) & Tri 1 (16:9 right-wing green)
        push_cmd(
            &mut dl,
            (0x06 << 24) | (2 << 8) | 4,
            (6 << 16) | (8 << 8) | 10,
        );
        // Draw Tri 2 (21:9 far-left-wing cyan)
        push_cmd(&mut dl, (0x05 << 24) | (12 << 16) | (14 << 8) | 16, 0);
    }

    // Switch to Orthographic 2D projection and draw the yellow 32x32 HUD quad
    push_cmd(&mut dl, (0xda << 24) | 0x07, MTX_ORTHO_ADDR);
    push_cmd(&mut dl, (0x01 << 24) | (4 << 12) | (4 * 2), VTX_ORTHO_ADDR);
    push_cmd(&mut dl, (0x06 << 24) | (2 << 8) | 4, (4 << 8) | 6);

    // Draw a 2D TextureRectangle HUD sprite (bright sky-blue) at guest [64, 80) x [16, 32) (16x16 px).
    // Copy mode (CycleType::Copy = 2 << 20), RGBA16 16x16 tile in TMEM slot 0.
    push_cmd(&mut dl, (0xef << 24) | (2 << 20), 0);
    // G_SETTIMG (0xfd): fmt=RGBA(0), siz=16b(2), width=16-1=15
    push_cmd(&mut dl, (0xfd << 24) | (2 << 19) | 15, TEX_HUD_ADDR);
    // G_SETTILE (0xf5): load tile 7, fmt=RGBA(0), siz=16b(2), line=0, tmem=0
    push_cmd(&mut dl, (0xf5 << 24) | (2 << 19), 7 << 24);
    // G_LOADBLOCK (0xf3): tile=7, uls=0, ult=0, lrs=255, dxt=512
    push_cmd(&mut dl, 0xf3 << 24, (7 << 24) | (255 << 12) | 512);
    // G_SETTILE (0xf5): render tile 0, fmt=RGBA(0), siz=16b(2), line=4 (16*2/8), tmem=0
    push_cmd(&mut dl, (0xf5 << 24) | (2 << 19) | (4 << 9), 0);
    // G_SETTILESIZE (0xf2): tile=0, uls=0, ult=0, lrs=15<<2, lrt=15<<2
    push_cmd(&mut dl, 0xf2 << 24, ((15 * 4) << 12) | (15 * 4));
    // G_TEXRECT (0xe4) + G_RDPHALF_1 (0xe1) + G_RDPHALF_2 (0xf1):
    // Copy mode inclusive lrx=79, lry=31, ulx=64, uly=16, dsdx=4<<10 (4096), dtdy=1<<10 (1024).
    push_cmd(
        &mut dl,
        (0xe4 << 24) | ((79 * 4) << 12) | (31 * 4),
        ((64 * 4) << 12) | (16 * 4),
    );
    push_cmd(&mut dl, 0xe1 << 24, 0);
    push_cmd(&mut dl, 0xf1 << 24, (4096 << 16) | 1024);

    // Draw a 2D FillRectangle HUD bar (magenta) at guest [240, 288) x [200, 216) (48x16 px)
    let magenta = pack_rgba5551(248, 0, 248, true);
    let magenta_pair = (u32::from(magenta) << 16) | u32::from(magenta);
    push_cmd(&mut dl, (0xef << 24) | (3 << 20), 0);
    push_cmd(&mut dl, 0xf7 << 24, magenta_pair);
    push_cmd(
        &mut dl,
        (0xf6 << 24) | ((287 * 4) << 12) | (215 * 4),
        ((240 * 4) << 12) | (200 * 4),
    );

    // G_RDPFULLSYNC + G_ENDDL
    push_cmd(&mut dl, 0xe9 << 24, 0);
    push_cmd(&mut dl, 0xdf << 24, 0);

    let mut view = RdramViewMut::from_storage(rdram);
    for (i, (w0, w1)) in dl.into_iter().enumerate() {
        let off = DL_ADDR + (i as u32) * 8;
        view.write_u32(RdramAddr::from_offset(off), w0);
        view.write_u32(RdramAddr::from_offset(off + 4), w1);
    }
}

#[cfg(feature = "host-gpu-tests")]
fn make_vi_registers(fb_addr: u32) -> ViScanoutRegisters {
    let mut words = [0u32; ViScanoutRegisters::WORD_COUNT];
    // STATUS: 16-bit RGBA5551 (2), AA mode ResampleOnly (2 << 8)
    words[0] = 0x0000_0202;
    words[1] = fb_addr;
    words[2] = 320;
    words[6] = 525;
    words[9] = 320;
    words[10] = 240 * 2;
    words[12] = 1024;
    words[13] = 1024;
    ViScanoutRegisters::from_words(words)
}

#[cfg(feature = "host-gpu-tests")]
fn present_and_wait_geometry(
    backend: &mut WgpuBackend,
    rdram: &[u8],
    tick: u64,
) -> PresentedPostViField {
    let regs = make_vi_registers(FB_ADDR);
    let vi = ViPresentation {
        blanked: false,
        fade: None,
        repeat_line: false,
        noise_seed: tick,
        scanout: ViScanoutState::Registers(regs),
    };
    backend
        .present(PresentRequest::live(
            vi,
            PhysicalRdramRead::from_storage(rdram),
        ))
        .expect("present ok");
    let PresentedPostViFieldAvailability::Ready(field) = backend.take_presented_post_vi_field()
    else {
        panic!("expected Ready post-VI field");
    };
    backend
        .presentation_geometry_control()
        .wait_for_field(
            &field,
            backend.diagnostic_wait_timeout(std::time::Duration::from_secs(15)),
        )
        .expect("presentation geometry finished cleanly")
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

#[cfg(feature = "host-gpu-tests")]
fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let off = ((y * width + x) * 4) as usize;
    [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]
}

#[cfg(feature = "host-gpu-tests")]
fn bounding_box_matching(
    rgba: &[u8],
    width: u32,
    height: u32,
    pred: impl Fn([u8; 4]) -> bool,
) -> Option<(u32, u32, u32, u32)> {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut any = false;
    for y in 0..height {
        for x in 0..width {
            if pred(pixel_at(rgba, width, x, y)) {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                any = true;
            }
        }
    }
    any.then_some((min_x, min_y, max_x + 1, max_y + 1))
}

#[test]
fn widescreen_toggle_never_alters_guest_rdram_or_simulation_digest() {
    let imem_bytes = [0x5au8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        imem_bytes,
        1,
    ));
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let run_mode = |backend: &mut WgpuBackend,
                    rsp_mem: &mut RspMemory,
                    mode: PresentationWidescreenMode|
     -> [u8; 32] {
        backend
            .presentation_geometry_control()
            .set_widescreen_mode(mode);
        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        write_widescreen_test_scene(&mut rdram, true);
        let status = backend
            .process_task(&mut rdram, rsp_mem, &make_task(DL_ADDR), 0)
            .expect("process_task ok");
        assert_eq!(status, FrameStatus::Complete);
        assert_eq!(backend.last_dp_full_sync(), DpFullSyncStatus::Reached);
        sha256(&rdram)
    };

    let hash_classic_1 = run_mode(
        &mut backend,
        &mut rsp_mem,
        PresentationWidescreenMode::Classic,
    );
    let hash_16_9 = run_mode(
        &mut backend,
        &mut rsp_mem,
        PresentationWidescreenMode::Wide16x9,
    );
    let hash_21_9 = run_mode(
        &mut backend,
        &mut rsp_mem,
        PresentationWidescreenMode::Ultra21x9,
    );
    let hash_classic_2 = run_mode(
        &mut backend,
        &mut rsp_mem,
        PresentationWidescreenMode::Classic,
    );

    assert_eq!(
        hash_classic_1, hash_16_9,
        "16:9 Wide MUST leave guest RDRAM 100% bit-identical to 4:3 Classic"
    );
    assert_eq!(
        hash_classic_1, hash_21_9,
        "21:9 Ultra MUST leave guest RDRAM 100% bit-identical to 4:3 Classic"
    );
    assert_eq!(
        hash_classic_1, hash_classic_2,
        "toggling back to 4:3 Classic MUST remain 100% bit-identical"
    );
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn true_widescreen_gpu_widens_3d_wings_preserves_2d_hud_and_switches_live() {
    let imem_bytes = [0x6cu8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        imem_bytes,
        1,
    ));
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let control = backend.presentation_geometry_control();
    control.set_scale(Some(PresentationGeometryScale::X2));
    control.set_msaa(PresentationMsaa::Off);
    // Enable HLE provenance capture so 4:3 Classic baseline also renders through
    // the 2x host HD geometry path, letting us compare 4:3 vs 16:9 vs 21:9
    // pixel dimensions directly at 2x!
    control.set_motion_capture_enabled(true);

    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];

    let render_frame = |backend: &mut WgpuBackend,
                        rsp_mem: &mut RspMemory,
                        rdram: &mut [u8],
                        mode: PresentationWidescreenMode,
                        include_persp: bool,
                        tick: u64|
     -> (u32, u32, Vec<u8>, [u8; 32]) {
        backend
            .presentation_geometry_control()
            .set_widescreen_mode(mode);
        rdram.fill(0);
        write_widescreen_test_scene(rdram, include_persp);
        let status = backend
            .process_task(rdram, rsp_mem, &make_task(DL_ADDR), 0)
            .expect("process_task ok");
        assert_eq!(status, FrameStatus::Complete);
        let rdram_digest = sha256(rdram);
        let field = present_and_wait_geometry(backend, rdram, tick);
        let geom = field.presentation_geometry().unwrap_or_else(|err| {
            panic!(
                "presentation geometry failed for mode={mode:?}, include_persp={include_persp}, \
                 native={}x{}, last_diag={:?}, err={err:?}",
                field.width(),
                field.height(),
                backend
                    .presentation_geometry_control()
                    .last_fallback_diagnostic()
            )
        });
        let w = geom.width();
        let h = geom.height();
        let rgba = geom.rgba8().to_vec();
        (w, h, rgba, rdram_digest)
    };

    let is_red = |p: [u8; 4]| p[0] > 200 && p[1] < 40 && p[2] < 40;
    let is_green = |p: [u8; 4]| p[0] < 40 && p[1] > 200 && p[2] < 40;
    let is_cyan = |p: [u8; 4]| p[0] < 40 && p[1] > 200 && p[2] > 200;
    let is_yellow = |p: [u8; 4]| p[0] > 200 && p[1] > 200 && p[2] < 40;
    let is_magenta = |p: [u8; 4]| p[0] > 200 && p[1] < 40 && p[2] > 200;
    let is_sky_blue = |p: [u8; 4]| p[0] < 64 && p[1] > 100 && p[1] < 170 && p[2] > 200;

    // 1. Baseline 4:3 Classic (640x480 at 2x).
    let (w43, h43, rgba43, digest43) = render_frame(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        PresentationWidescreenMode::Classic,
        true,
        10,
    );
    assert_eq!((w43, h43), (640, 480));
    let red_43 =
        bounding_box_matching(&rgba43, w43, h43, is_red).expect("center red visible in 4:3");
    assert!(
        bounding_box_matching(&rgba43, w43, h43, is_green).is_none(),
        "right-wing green 3D triangle must NOT appear in 4:3"
    );
    assert!(
        bounding_box_matching(&rgba43, w43, h43, is_cyan).is_none(),
        "far-left cyan 3D triangle must NOT appear in 4:3"
    );
    let hud_ortho_43 =
        bounding_box_matching(&rgba43, w43, h43, is_yellow).expect("yellow ortho HUD visible");
    let hud_tex_43 = bounding_box_matching(&rgba43, w43, h43, is_sky_blue)
        .expect("sky-blue texrect HUD visible");
    let hud_fill_43 =
        bounding_box_matching(&rgba43, w43, h43, is_magenta).expect("magenta fill HUD visible");
    let red_w_43 = red_43.2 - red_43.0;
    let hud_ortho_w_43 = hud_ortho_43.2 - hud_ortho_43.0;
    let hud_ortho_h_43 = hud_ortho_43.3 - hud_ortho_43.1;
    let hud_tex_w_43 = hud_tex_43.2 - hud_tex_43.0;
    let hud_tex_h_43 = hud_tex_43.3 - hud_tex_43.1;
    let hud_fill_w_43 = hud_fill_43.2 - hud_fill_43.0;

    // 2. Live switch to 16:9 Wide (852x480 at 2x):
    //    - Right-wing green triangle appears in extended right wing (x >= (53 + 320) * 2 = 746).
    //    - Far-left 21:9 cyan triangle stays outside 16:9.
    //    - Center red 3D triangle, yellow ortho HUD square, and magenta fill HUD bar keep exact
    //      unstretched pixel dimensions!
    let (w16, h16, rgba16, digest16) = render_frame(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        PresentationWidescreenMode::Wide16x9,
        true,
        20,
    );
    assert_eq!(digest16, digest43, "16:9 Wide must not alter RDRAM digest");
    assert_eq!((w16, h16), (852, 480));
    let red_16 = bounding_box_matching(&rgba16, w16, h16, is_red).expect("center red in 16:9");
    let green_16 = bounding_box_matching(&rgba16, w16, h16, is_green)
        .expect("extended right-wing green 3D triangle MUST render in 16:9");
    assert!(
        green_16.0 >= (53 + 320) * 2,
        "green triangle must live inside extended 16:9 right wing, got {green_16:?}"
    );
    assert!(
        bounding_box_matching(&rgba16, w16, h16, is_cyan).is_none(),
        "far-left 21:9 cyan triangle must stay outside 16:9"
    );
    let hud_ortho_16 =
        bounding_box_matching(&rgba16, w16, h16, is_yellow).expect("yellow ortho HUD in 16:9");
    let hud_tex_16 = bounding_box_matching(&rgba16, w16, h16, is_sky_blue)
        .expect("sky-blue texrect HUD in 16:9");
    let hud_fill_16 =
        bounding_box_matching(&rgba16, w16, h16, is_magenta).expect("magenta fill HUD in 16:9");
    assert!(
        (red_16.2 - red_16.0).abs_diff(red_w_43) <= 2,
        "center 3D triangle must NOT stretch horizontally: 16:9={} vs 4:3={}",
        red_16.2 - red_16.0,
        red_w_43
    );
    assert_eq!(
        (
            hud_ortho_16.2 - hud_ortho_16.0,
            hud_ortho_16.3 - hud_ortho_16.1
        ),
        (hud_ortho_w_43, hud_ortho_h_43),
        "orthographic 2D HUD square MUST stay unstretched in 16:9"
    );
    assert_eq!(
        hud_ortho_16.0,
        hud_ortho_43.0 + 53 * 2,
        "orthographic 2D HUD must stay centered inside 4:3 safe area"
    );
    assert_eq!(
        (hud_tex_16.2 - hud_tex_16.0, hud_tex_16.3 - hud_tex_16.1),
        (hud_tex_w_43, hud_tex_h_43),
        "TextureRectangle HUD sprite MUST stay unstretched in 16:9"
    );
    assert_eq!(
        hud_tex_16.0,
        hud_tex_43.0 + 53 * 2,
        "TextureRectangle HUD sprite must stay centered inside 4:3 safe area in 16:9"
    );
    assert_eq!(
        hud_fill_16.2 - hud_fill_16.0,
        hud_fill_w_43,
        "FillRectangle HUD bar MUST stay unstretched in 16:9"
    );

    // 3. Live switch to 21:9 Ultra (1120x480 at 2x):
    //    - BOTH right-wing green AND far-left-wing cyan triangles render in extended wings!
    //    - Orthographic HUD & FillRect HUD stay exact unstretched size centered by +120*2!
    let (w21, h21, rgba21, digest21) = render_frame(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        PresentationWidescreenMode::Ultra21x9,
        true,
        30,
    );
    assert_eq!(digest21, digest43, "21:9 Ultra must not alter RDRAM digest");
    assert_eq!((w21, h21), (1120, 480));
    let green_21 = bounding_box_matching(&rgba21, w21, h21, is_green)
        .expect("right-wing green 3D triangle MUST render in 21:9");
    let cyan_21 = bounding_box_matching(&rgba21, w21, h21, is_cyan)
        .expect("far-left-wing cyan 3D triangle MUST render in 21:9");
    assert!(
        cyan_21.2 <= 120 * 2,
        "cyan triangle must live inside extended 21:9 left wing, got {cyan_21:?}"
    );
    assert!(
        green_21.0 >= (120 + 320) * 2,
        "green triangle must live inside extended 21:9 right wing, got {green_21:?}"
    );
    let hud_ortho_21 =
        bounding_box_matching(&rgba21, w21, h21, is_yellow).expect("yellow ortho HUD in 21:9");
    let hud_tex_21 = bounding_box_matching(&rgba21, w21, h21, is_sky_blue)
        .expect("sky-blue texrect HUD in 21:9");
    let hud_fill_21 =
        bounding_box_matching(&rgba21, w21, h21, is_magenta).expect("magenta fill HUD in 21:9");
    assert_eq!(
        (
            hud_ortho_21.2 - hud_ortho_21.0,
            hud_ortho_21.3 - hud_ortho_21.1
        ),
        (hud_ortho_w_43, hud_ortho_h_43),
        "orthographic 2D HUD square MUST stay unstretched in 21:9"
    );
    assert_eq!(
        hud_ortho_21.0,
        hud_ortho_43.0 + 120 * 2,
        "orthographic 2D HUD must stay centered inside 4:3 safe area in 21:9"
    );
    assert_eq!(
        (hud_tex_21.2 - hud_tex_21.0, hud_tex_21.3 - hud_tex_21.1),
        (hud_tex_w_43, hud_tex_h_43),
        "TextureRectangle HUD sprite MUST stay unstretched in 21:9"
    );
    assert_eq!(
        hud_tex_21.0,
        hud_tex_43.0 + 120 * 2,
        "TextureRectangle HUD sprite must stay centered inside 4:3 safe area in 21:9"
    );
    assert_eq!(
        hud_fill_21.2 - hud_fill_21.0,
        hud_fill_w_43,
        "FillRectangle HUD bar MUST stay unstretched in 21:9"
    );

    // 4. Pure orthographic/2D scene while 21:9 Ultra is active -> MUST fall back cleanly
    //    to pillarboxed 4:3 (no widened width) without panics or glitches!
    backend
        .presentation_geometry_control()
        .set_widescreen_mode(PresentationWidescreenMode::Ultra21x9);
    rdram.fill(0);
    write_widescreen_test_scene(&mut rdram, false);
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(DL_ADDR), 0)
            .expect("2d-only process_task ok"),
        FrameStatus::Complete
    );
    let regs = make_vi_registers(FB_ADDR);
    let vi = ViPresentation {
        blanked: false,
        fade: None,
        repeat_line: false,
        noise_seed: 40,
        scanout: ViScanoutState::Registers(regs),
    };
    backend
        .present(PresentRequest::live(
            vi,
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .expect("present 2d ok");
    let PresentedPostViFieldAvailability::Ready(field_2d) = backend.take_presented_post_vi_field()
    else {
        panic!("expected Ready 2D post-VI field");
    };
    // No widened 3D pass was published, so either native 4:3 fallback or 4:3 640px geometry!
    if let Ok(done_2d) = backend.presentation_geometry_control().wait_for_field(
        &field_2d,
        backend.diagnostic_wait_timeout(std::time::Duration::from_secs(10)),
    ) {
        if let Ok(geom_2d) = done_2d.presentation_geometry() {
            assert_eq!(
                geom_2d.width(),
                640,
                "pure 2D/orthographic scene MUST NOT be widened to 21:9"
            );
        }
    }

    // 5. Live switch back to 4:3 Classic -> 100% bit-identical to baseline 4:3!
    let (w43_after, h43_after, rgba43_after, digest43_after) = render_frame(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        PresentationWidescreenMode::Classic,
        true,
        50,
    );
    assert_eq!((w43_after, h43_after), (w43, h43));
    assert_eq!(digest43_after, digest43);
    assert_eq!(
        sha256(&rgba43_after),
        sha256(&rgba43),
        "live switch 4:3 -> 16:9 -> 21:9 -> 4:3 MUST return 100% bit-identical 4:3 pixels"
    );

    // 6. Verify widescreen ALSO works standalone when motion_capture_enabled is OFF
    //    (ordinary player toggling 16:9 / 21:9 without 120 Hz interpolation), AND
    //    verify LLE / unadmitted IMEM fallback clears widescreen cleanly!
    backend
        .presentation_geometry_control()
        .set_motion_capture_enabled(false);
    let (w16_solo, h16_solo, rgba16_solo, digest16_solo) = render_frame(
        &mut backend,
        &mut rsp_mem,
        &mut rdram,
        PresentationWidescreenMode::Wide16x9,
        true,
        60,
    );
    assert_eq!(digest16_solo, digest43);
    assert_eq!((w16_solo, h16_solo), (852, 480));
    assert!(
        bounding_box_matching(&rgba16_solo, w16_solo, h16_solo, is_green).is_some(),
        "16:9 Wide must widen 3D wings even when motion_capture_enabled is false"
    );

    // Unadmitted IMEM (LLE fallback) invalidates the widescreen pass cleanly.
    let mut lle_rsp = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        [0xeeu8; RSP_MEMORY_BANK_SIZE],
        1,
    ));
    let lle_status = backend
        .process_task(&mut rdram, &mut lle_rsp, &make_task(DL_ADDR), 0)
        .expect("unadmitted IMEM returns NeedsLle");
    assert!(matches!(lle_status, FrameStatus::NeedsLle { .. }));
    let vi_lle = ViPresentation {
        blanked: false,
        fade: None,
        repeat_line: false,
        noise_seed: 70,
        scanout: ViScanoutState::Registers(make_vi_registers(FB_ADDR)),
    };
    backend
        .present(PresentRequest::live(
            vi_lle,
            PhysicalRdramRead::from_storage(&rdram),
        ))
        .expect("present LLE ok");
    let PresentedPostViFieldAvailability::Ready(field_lle) = backend.take_presented_post_vi_field()
    else {
        panic!("expected Ready LLE post-VI field");
    };
    assert!(
        field_lle.presentation_geometry().is_err(),
        "LLE fallback MUST NOT serve stale widened 3D geometry"
    );
}

/// Discriminating regression test: a perspective 3D triangle crossing the near
/// plane produces a 2-triangle clipped fan in guest RDP words.
/// `WidescreenBatchJoiner` MUST emit exactly ONE `Perspective3dTriangle` op and
/// ZERO duplicate `Non3dDraw` ops for the 2nd+ fan pieces.
#[test]
fn near_plane_clipped_fan_emits_single_perspective_op_with_zero_duplicate_non3d_draws() {
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    write_viewport(&mut rdram, VP_ADDR, 320, 240);

    // Standard N64 perspective matrix (`near = 10, far = 1000`):
    // clip.z = -1.02 * z - 20.2, clip.w = -z.
    // Near plane (`z + w = 0`) sits at `z = -10`:
    //   z = -100 => clip.w = 100, clip.z = +81.8 (inside: z + w > 0, w - z > 0)
    //   z = -5   => clip.w = 5,   clip.z = -15.1 (behind near plane: z + w = -10.1 < 0)
    // A triangle with 2 vertices at z = -100 and 1 vertex at z = -5 clips
    // against the near plane into a 4-vertex quad -> 2-triangle fan!
    let persp_row = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, -1.02, -1.0],
        [0.0, 0.0, -20.2, 0.0],
    ];
    write_n64_mtx(&mut rdram, MTX_PERSP_ADDR, persp_row);
    let identity_row = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    write_n64_mtx(&mut rdram, MTX_ID_ADDR, identity_row);

    let orange = [248, 128, 0, 255];
    write_vtx(&mut rdram, VTX_PERSP_ADDR, [-40, -20, -100], orange);
    write_vtx(&mut rdram, VTX_PERSP_ADDR + 16, [40, -20, -100], orange);
    write_vtx(&mut rdram, VTX_PERSP_ADDR + 32, [0, 3, -5], orange);

    let mut dl: Vec<(u32, u32)> = Vec::new();
    push_cmd(&mut dl, 0xed << 24, ((320 * 4) << 12) | (240 * 4));
    push_cmd(&mut dl, (0xef << 24) | (3 << 20), 0);
    let navy = pack_rgba5551(0, 0, 32, true);
    let navy_pair = (u32::from(navy) << 16) | u32::from(navy);
    push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, FB_ADDR);
    push_cmd(&mut dl, 0xf7 << 24, navy_pair);
    push_cmd(&mut dl, (0xf6 << 24) | ((319 * 4) << 12) | (239 * 4), 0);
    push_cmd(&mut dl, (0xdc << 24) | (1 << 19) | 0x08, VP_ADDR);
    let combine_w0: u32 =
        (0xfc << 24) | (15 << 20) | (31 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 31;
    let combine_w1: u32 = (15 << 28)
        | (15 << 24)
        | (7 << 21)
        | (7 << 18)
        | (4 << 15)
        | (4 << 12)
        | (7 << 9)
        | (4 << 6)
        | (4 << 3)
        | 4;
    push_cmd(&mut dl, combine_w0, combine_w1);
    push_cmd(&mut dl, 0xef << 24, 0x0040_0000);
    push_cmd(&mut dl, 0xd9 << 24, 0x0020_0004);
    push_cmd(&mut dl, (0xda << 24) | 0x03, MTX_ID_ADDR);
    push_cmd(&mut dl, (0xda << 24) | 0x07, MTX_PERSP_ADDR);
    push_cmd(&mut dl, (0x01 << 24) | (3 << 12) | (3 * 2), VTX_PERSP_ADDR);
    push_cmd(&mut dl, (0x05 << 24) | (2 << 8) | 4, 0);
    push_cmd(&mut dl, 0xe9 << 24, 0);
    push_cmd(&mut dl, 0xdf << 24, 0);

    {
        let mut view = RdramViewMut::from_storage(&mut rdram);
        for (i, (w0, w1)) in dl.into_iter().enumerate() {
            let off = DL_ADDR + (i as u32) * 8;
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
        }
    }

    let lowered = crate::hle::lower_display_list_with_presentation_hooks(
        KnownGraphicsUcode::F3dEx2,
        &rdram,
        &make_task(DL_ADDR),
        crate::OtherMode::POWER_ON,
        None,
        Some(crate::hle::widescreen::HleWidescreenRecorder::new()),
    )
    .expect("lowering succeeds");

    let ws_lowered = lowered.widescreen().expect("widescreen recorded");
    assert_eq!(ws_lowered.triangles.len(), 1);
    let tri_span = ws_lowered.triangles[0].rdp_word_end - ws_lowered.triangles[0].rdp_word_start;
    // Shaded raw triangle is 12 x 64-bit words = 24 u32 words; a 2-triangle fan is 48 u32 words.
    assert!(
        tri_span >= 48,
        "near-plane clip must produce >= 2 guest fan triangles (got {tri_span} u32 words)"
    );

    let rdp_state = crate::RdpState::default();
    let phys_tmem = crate::tmem::PhysicalTmemState::try_new().expect("PhysicalTmemState::try_new");
    let committed = crate::hle::execute::execute_lowered_display_list_inner(
        &lowered,
        &rdram,
        &rdp_state,
        &phys_tmem,
        None,
        crate::TriangleTargetExtent {
            width: 320,
            height: 240,
        },
        None,
        None,
        crate::hle::execute::MAX_HLE_STAGED_BYTES,
    )
    .expect("HLE execution succeeds");

    let pending_ws = committed
        .pending_widescreen
        .expect("pending widescreen pass created");
    let persp_count = pending_ws
        .replay_pass
        .ops
        .iter()
        .filter(|op| {
            matches!(
                op,
                crate::hle::widescreen::WidescreenReplayOp::Perspective3dTriangle { .. }
            )
        })
        .count();
    let non3d_count = pending_ws
        .replay_pass
        .ops
        .iter()
        .filter(|op| {
            matches!(
                op,
                crate::hle::widescreen::WidescreenReplayOp::Non3dDraw { .. }
            )
        })
        .count();
    assert_eq!(
        persp_count, 1,
        "near-plane clipped fan must produce exactly 1 Perspective3dTriangle op"
    );
    assert_eq!(
        non3d_count, 0,
        "2nd+ clipped fan pieces MUST NOT fall through as duplicate Non3dDraw ops"
    );
}

/// Regression test: enabling 120 Hz motion capture alongside 16:9 widescreen
/// produces zero motion endpoint corruption, refuses motion slot submission
/// cleanly with `UnsupportedScaleOrMode`, and renders both 16:9 and 4:3 with
/// zero width mismatch or wgpu validation errors.
#[cfg(feature = "host-gpu-tests")]
#[test]
fn widescreen_with_motion_capture_enabled_has_zero_endpoint_collision_or_validation_error() {
    use crate::interpolation::cadence::RationalAlpha;
    use crate::interpolation::matching::{plan_frame_pair, PlannerScratch};
    use crate::interpolation::scene::{
        InterpTelemetryCounters, MotionGuardPolicy, OverlayRevision, TaskSeq,
    };
    use crate::interpolation::tests::scenes::{
        scene_discriminating_translation_midpoint, write_synthetic_f3dex2_scene_to_rdram,
        SyntheticF3dex2Layout,
    };
    use crate::production::{
        MotionEndpointKey, MotionEndpoints, MotionRenderRefusal, MotionSlotKey, MotionSlotRequest,
    };
    use std::sync::Arc;

    let imem_bytes = [0x6du8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        imem_bytes,
        1,
    ));
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let control = backend.presentation_geometry_control();
    control.set_scale(Some(PresentationGeometryScale::X2));
    control.set_msaa(PresentationMsaa::Off);
    control.set_motion_capture_enabled(true);

    // 1. Capture two valid 4:3 HLE frames so we have a real `PlannedPair`.
    let script = scene_discriminating_translation_midpoint(0);
    let layout = SyntheticF3dex2Layout {
        fb_addr: FB_ADDR,
        ..Default::default()
    };
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    for (idx, alpha) in [(1u64, 0.0f64), (2u64, 1.0f64)] {
        write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, alpha, false, layout);
        assert_eq!(
            backend
                .process_task(&mut rdram, &mut rsp_mem, &make_task(layout.dl_addr), 0)
                .expect("4:3 motion frame ok"),
            FrameStatus::Complete
        );
        let field = present_and_wait_geometry(&mut backend, &rdram, idx * 1_562_500);
        let geom = field.presentation_geometry().expect("4:3 2x geometry ok");
        assert_eq!((geom.width(), geom.height()), (640, 480));
    }
    let samples = control.latest_motion_samples();
    assert_eq!(samples.len(), 2, "two 4:3 motion samples captured");
    let mut scratch = PlannerScratch::default();
    let mut telemetry = InterpTelemetryCounters::default();
    let pair = Arc::new(
        plan_frame_pair(
            Arc::clone(&samples[0].snapshot),
            Arc::clone(&samples[1].snapshot),
            &MotionGuardPolicy::v1(),
            &mut scratch,
            &mut telemetry,
        )
        .expect("real 4:3 pair accepted by Guard Policy v1"),
    );

    // 2. Switch live to 16:9 Wide while motion capture is still enabled:
    //    - Old 4:3 motion samples are invalidated immediately.
    //    - 16:9 frame renders cleanly at 852x480 with zero width mismatch or wgpu errors.
    control.set_widescreen_mode(PresentationWidescreenMode::Wide16x9);
    assert!(
        control.latest_motion_samples().is_empty(),
        "switching to widescreen must invalidate stale 4:3 motion samples"
    );
    rdram.fill(0);
    write_widescreen_test_scene(&mut rdram, true);
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(DL_ADDR), 0)
            .expect("16:9 process_task ok"),
        FrameStatus::Complete
    );
    let field_16 = present_and_wait_geometry(&mut backend, &rdram, 5_000_000);
    let geom_16 = field_16
        .presentation_geometry()
        .expect("16:9 geometry rendered cleanly even with motion capture enabled");
    assert_eq!((geom_16.width(), geom_16.height()), (852, 480));

    // 3. Submitting a motion slot while widened MUST be refused cleanly before touching endpoints.
    let epoch = control.scene_epoch();
    let refusal = control.submit_motion_slot(MotionSlotRequest {
        slot_key: MotionSlotKey {
            epoch,
            prev_seq: TaskSeq::new(1),
            curr_seq: TaskSeq::new(2),
            overlay_rev: OverlayRevision::default(),
            deadline_index: 1,
        },
        pair,
        prev_sample: Arc::clone(&samples[0]),
        curr_sample: Arc::clone(&samples[1]),
        endpoints: MotionEndpoints::WorkerCached {
            prev_key: MotionEndpointKey::Hle(1),
            curr_key: MotionEndpointKey::Hle(2),
        },
        native: field_16.share_native_field(),
        alpha: RationalAlpha::try_new(1, 2).unwrap(),
        scale: PresentationGeometryScale::X2,
        msaa: PresentationMsaa::Off,
        force_full_reconstruct: false,
    });
    assert_eq!(
        refusal,
        Err(MotionRenderRefusal::UnsupportedScaleOrMode),
        "motion slots MUST be refused while widescreen mode is active"
    );

    // 4. Switching back to 4:3 Classic renders 640x480 cleanly with zero poisoned pipeline.
    control.set_widescreen_mode(PresentationWidescreenMode::Classic);
    rdram.fill(0);
    write_widescreen_test_scene(&mut rdram, true);
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(DL_ADDR), 0)
            .expect("classic process_task ok"),
        FrameStatus::Complete
    );
    let field_43 = present_and_wait_geometry(&mut backend, &rdram, 7_000_000);
    let geom_43 = field_43
        .presentation_geometry()
        .expect("4:3 Classic recovers cleanly after widened + motion capture");
    assert_eq!((geom_43.width(), geom_43.height()), (640, 480));
}

#[test]
fn presentation_catalog_observes_unadmitted_sdk_banner_without_mutating_rdram() {
    use crate::hle::{GraphicsHleOutcome, HleFallbackReason};

    // Unadmitted IMEM (admit_hle_imem_text is NEVER called!) paired with a
    // clean-room public Nintendo SDK F3DEX2 v2.08 ASCII banner in DMEM.
    let imem_bytes = [0x9du8; RSP_MEMORY_BANK_SIZE];
    let mut sdk_dmem = [0u8; RSP_MEMORY_BANK_SIZE];
    let banner = b"RSP Gfx ucode F3DEX         fifo 2.08  Nintendo.\0";
    sdk_dmem[0x138..0x138 + banner.len()].copy_from_slice(banner);

    let mut rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        sdk_dmem,
        imem_bytes,
        1,
    ));
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });

    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    write_widescreen_test_scene(&mut rdram, true);
    let before_digest = sha256(&rdram);
    let expected_imem_digest = crate::hle::UcodeDigest::from_text(&imem_bytes);

    // 1. In Classic 4:3 with no motion/high-precision capture, unadmitted IMEM
    //    declines immediately with zero HLE work.
    let status_43 = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(DL_ADDR), 0)
        .expect("classic process_task ok");
    assert_eq!(
        status_43,
        FrameStatus::NeedsLle {
            ucode_sha256: expected_imem_digest.as_bytes()
        }
    );
    assert_eq!(
        backend.last_hle_outcome(),
        Some(&GraphicsHleOutcome::FallbackToLle {
            digest: expected_imem_digest,
            reason: HleFallbackReason::UnadmittedDigest,
        })
    );
    assert_eq!(sha256(&rdram), before_digest);

    // 2. Enabling 16:9 Wide activates Presentation-only shadow observation on
    //    the exact same unadmitted IMEM: returns NeedsLle so LLE stays the sole
    //    authority for guest RDRAM, leaves RDRAM 100% bit-identical, and records
    //    PresentationObserved { ucode: F3dEx2 }.
    backend
        .presentation_geometry_control()
        .set_widescreen_mode(PresentationWidescreenMode::Wide16x9);
    let status_16 = backend
        .process_task(&mut rdram, &mut rsp_mem, &make_task(DL_ADDR), 0)
        .expect("widescreen shadow process_task ok");
    assert_eq!(
        status_16,
        FrameStatus::NeedsLle {
            ucode_sha256: expected_imem_digest.as_bytes()
        }
    );
    assert!(
        matches!(
            backend.last_hle_outcome(),
            Some(GraphicsHleOutcome::PresentationObserved {
                ucode: KnownGraphicsUcode::F3dEx2,
                rdp_words_emitted,
            }) if *rdp_words_emitted > 0
        ),
        "expected PresentationObserved for SDK F3DEX2 banner, got {:?}",
        backend.last_hle_outcome()
    );
    assert_eq!(
        sha256(&rdram),
        before_digest,
        "Presentation-only shadow HLE must NEVER mutate guest RDRAM"
    );

    // 3. Raw MMIO observation seam (`observe_raw_gfx_task`) observes immutable
    //    RDRAM identically and declines custom third-party DMEM banners cleanly.
    backend.observe_raw_gfx_task(&rdram, &rsp_mem, &make_task(DL_ADDR));
    assert!(matches!(
        backend.last_hle_outcome(),
        Some(GraphicsHleOutcome::PresentationObserved {
            ucode: KnownGraphicsUcode::F3dEx2,
            ..
        })
    ));

    let mut custom_dmem = [0u8; RSP_MEMORY_BANK_SIZE];
    let custom_banner = b"Custom Third-Party Geometry Microcode v1.0\0";
    custom_dmem[0x100..0x100 + custom_banner.len()].copy_from_slice(custom_banner);
    let custom_rsp = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        custom_dmem,
        imem_bytes,
        2,
    ));
    backend.observe_raw_gfx_task(&rdram, &custom_rsp, &make_task(DL_ADDR));
    assert_eq!(
        backend.last_hle_outcome(),
        Some(&GraphicsHleOutcome::FallbackToLle {
            digest: expected_imem_digest,
            reason: HleFallbackReason::UnadmittedDigest,
        })
    );
}

#[cfg(feature = "host-gpu-tests")]
fn submit_raw_dpc_words(
    backend: &mut WgpuBackend,
    session: &mut fn64_render::RawDpcAbiSession,
    rdram: &mut [u8],
    words: Vec<u32>,
) {
    use super::{admitted_fabric, full_sync_capture_in_layout};
    use fn64_render::RawDpcBackend;
    use fn64_render_ir::{CapturedGuestRead, DeferredGuestReadCapture, ResourceRegion};

    let cap =
        full_sync_capture_in_layout(words, fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32);
    let planned = RawDpcBackend::plan_raw_dpc(backend, session.plan_request(cap)).unwrap();
    let reads = {
        let view = fn64_runtime::RdramView::from_storage(rdram);
        DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let start = read.range().start().get();
                    let mut buf = vec![0u8; read.range().len() as usize];
                    view.copy_logical_bytes(RdramAddr::from_offset(start), &mut buf);
                    CapturedGuestRead::try_new(*read, buf).unwrap()
                })
                .collect(),
        )
    };
    let bound = session.finalize_and_submit(planned, reads).unwrap();
    let submission = bound.submission();
    let prepared = backend.execute_raw_dpc(bound).unwrap();
    let writes = backend.staged_guest_render_target_writes(submission);
    let committed = session
        .commit_guest_render_target_writes(prepared, writes.clone())
        .unwrap();
    let payloads = backend.committed_guest_render_target_bytes(submission);
    {
        let mut view = RdramViewMut::from_storage(rdram);
        for (write, bytes) in writes.iter().zip(&payloads) {
            let ResourceRegion::Rdram { range, .. } = write.access().region() else {
                panic!("render target lives in RDRAM");
            };
            let start = range.start().get();
            for (i, &b) in bytes.iter().enumerate() {
                view.write_u8(RdramAddr::from_offset(start + i as u32), b);
            }
        }
    }
    let mut fabric = admitted_fabric();
    let token = fabric.pending_dpc_submission().unwrap().token;
    let ready = fabric.prepare_dpc_commit(token).unwrap();
    backend.publish_raw_dpc(session.seal_publication(committed, ready).unwrap());
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn widescreen_widens_1cycle_shaded_fade_and_overscan_clear_while_centering_partial_ui() {
    // Exercise the real-play raw-DPC + shadow-HLE (`observe_raw_gfx_task`) path
    // with an unadmitted IMEM and a public Nintendo SDK F3DEX2 DMEM banner!
    let imem_bytes = [0x7eu8; RSP_MEMORY_BANK_SIZE];
    let mut sdk_dmem = [0u8; RSP_MEMORY_BANK_SIZE];
    let banner = b"RSP Gfx ucode F3DEX         fifo 2.08  Nintendo.\0";
    sdk_dmem[0x138..0x138 + banner.len()].copy_from_slice(banner);
    let rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        sdk_dmem,
        imem_bytes,
        1,
    ));
    let (mut backend, mut session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.enable_presented_post_vi_field_delivery().unwrap();

    let control = backend.presentation_geometry_control();
    control.set_scale(Some(PresentationGeometryScale::X2));
    control.set_msaa(PresentationMsaa::Off);

    // Build an F3DEX2 scene that exercises:
    // 1. Overscan-inset Z and Color clears `[8..312, 8..232]` (navy-blue clear).
    // 2. Combined M*V*P perspective matrix placed on MODELVIEW while PROJECTION
    //    is Identity (proving generic `mvp()` perspective classification).
    // 3. Untextured perspective triangle whose combiner references `TEXEL0`
    //    alongside a bound tile table (proving zero `NoTileBinding` GPU failure).
    // 4. Post-3D overscan-inset 1-cycle `FillRectangle` white fade `[12..308, 20..220]`
    //    driven by `PrimColor` while `SetFillColor` holds stale black.
    // 5. Post-3D partial 1-cycle `FillRectangle` red UI box `[24..72, 160..192]`.
    let build_scene = |rdram: &mut [u8]| {
        rdram.fill(0);
        write_viewport(rdram, VP_ADDR, 320, 240);
        let persp_row = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, -1.0, -1.0],
            [0.0, 0.0, -2.0, 0.0],
        ];
        let identity_row = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        write_n64_mtx(rdram, MTX_PERSP_ADDR, persp_row);
        write_n64_mtx(rdram, MTX_ID_ADDR, identity_row);

        let green = [0, 248, 0, 255];
        write_vtx(rdram, VTX_PERSP_ADDR, [118, 25, -100], green);
        write_vtx(rdram, VTX_PERSP_ADDR + 16, [108, -25, -100], green);
        write_vtx(rdram, VTX_PERSP_ADDR + 32, [128, -25, -100], green);

        let tex_white = pack_rgba5551(248, 248, 248, true);
        {
            let mut view = RdramViewMut::from_storage(rdram);
            for i in 0..(16u32 * 16) {
                view.write_u16(RdramAddr::from_offset(TEX_HUD_ADDR + i * 2), tex_white);
            }
        }

        let mut dl: Vec<(u32, u32)> = Vec::new();
        // Overscan scissor `[8..312, 8..232]`
        push_cmd(
            &mut dl,
            (0xed << 24) | ((8 * 4) << 12) | (8 * 4),
            ((312 * 4) << 12) | (232 * 4),
        );
        // Overscan-inset Z clear `[8..312, 8..232]`
        push_cmd(&mut dl, (0xef << 24) | (3 << 20), 0);
        push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, Z_ADDR);
        push_cmd(&mut dl, 0xf7 << 24, 0xfffc_fffc);
        push_cmd(
            &mut dl,
            (0xf6 << 24) | ((311 * 4) << 12) | (231 * 4),
            ((8 * 4) << 12) | (8 * 4),
        );
        // Overscan-inset color clear `[8..312, 8..232]` to deep blue `[0, 32, 160, 255]`
        let deep_blue = pack_rgba5551(0, 32, 160, true);
        let deep_blue_pair = (u32::from(deep_blue) << 16) | u32::from(deep_blue);
        push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, FB_ADDR);
        push_cmd(&mut dl, 0xfe << 24, Z_ADDR);
        push_cmd(&mut dl, 0xf7 << 24, deep_blue_pair);
        push_cmd(
            &mut dl,
            (0xf6 << 24) | ((311 * 4) << 12) | (231 * 4),
            ((8 * 4) << 12) | (8 * 4),
        );
        // Leave stale black in FillColor register to ensure 1-cycle fade reads PrimColor!
        push_cmd(&mut dl, 0xf7 << 24, 0x0001_0001);

        // Bind tile 0 in TMEM, then draw an UNTEXTURED perspective triangle with
        // TEXEL0 still wired in CombineParams (0, 0, 0, TEXEL0).
        push_cmd(&mut dl, (0xfd << 24) | (2 << 19) | 15, TEX_HUD_ADDR);
        push_cmd(&mut dl, (0xf5 << 24) | (2 << 19), 7 << 24);
        push_cmd(&mut dl, 0xf3 << 24, (7 << 24) | (255 << 12) | 512);
        push_cmd(&mut dl, (0xf5 << 24) | (2 << 19) | (4 << 9), 0);
        push_cmd(&mut dl, 0xf2 << 24, ((15 * 4) << 12) | (15 * 4));

        push_cmd(&mut dl, (0xdc << 24) | (1 << 19) | 0x08, VP_ADDR);
        // Combine: color = (0, 0, 0, TEXEL0(1)), alpha = (0, 0, 0, TEXEL0(1))
        let tex0_w0: u32 =
            (0xfc << 24) | (15 << 20) | (31 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 31;
        let tex0_w1: u32 = (15 << 28)
            | (15 << 24)
            | (7 << 21)
            | (7 << 18)
            | (1 << 15)
            | (1 << 12)
            | (7 << 9)
            | (1 << 6)
            | (1 << 3)
            | 1;
        push_cmd(&mut dl, tex0_w0, tex0_w1);
        push_cmd(&mut dl, 0xef << 24, 0x0040_0000);
        push_cmd(&mut dl, 0xd9 << 24, 0x0020_0004);
        // Identity on PROJECTION (0x07), perspective M*V*P on MODELVIEW (0x03)!
        push_cmd(&mut dl, (0xda << 24) | 0x07, MTX_ID_ADDR);
        push_cmd(&mut dl, (0xda << 24) | 0x03, MTX_PERSP_ADDR);
        push_cmd(&mut dl, (0x01 << 24) | (3 << 12) | (3 * 2), VTX_PERSP_ADDR);
        push_cmd(&mut dl, (0x05 << 24) | (2 << 8) | 4, 0);

        // Post-3D 1-cycle FillRectangle full-screen white fade `[12..308, 20..220]`
        // Combine: (0, 0, 0, PRIMITIVE(3)) in color & alpha.
        let prim_w0: u32 =
            (0xfc << 24) | (15 << 20) | (31 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 31;
        let prim_w1: u32 = (15 << 28)
            | (15 << 24)
            | (7 << 21)
            | (7 << 18)
            | (3 << 15)
            | (3 << 12)
            | (7 << 9)
            | (3 << 6)
            | (3 << 3)
            | 3;
        push_cmd(&mut dl, prim_w0, prim_w1);
        push_cmd(&mut dl, 0xef << 24, 0x0040_0000);
        push_cmd(&mut dl, 0xfa << 24, 0xf8f8_f8ff);
        push_cmd(
            &mut dl,
            (0xf6 << 24) | ((308 * 4) << 12) | (220 * 4),
            ((12 * 4) << 12) | (20 * 4),
        );

        // Post-3D partial 1-cycle FillRectangle red UI box `[24..72, 160..192]`
        push_cmd(&mut dl, 0xfa << 24, 0xf800_00ff);
        push_cmd(
            &mut dl,
            (0xf6 << 24) | ((72 * 4) << 12) | (192 * 4),
            ((24 * 4) << 12) | (160 * 4),
        );

        push_cmd(&mut dl, 0xe9 << 24, 0);
        push_cmd(&mut dl, 0xdf << 24, 0);

        let mut view = RdramViewMut::from_storage(rdram);
        for (i, (w0, w1)) in dl.into_iter().enumerate() {
            let off = DL_ADDR + (i as u32) * 8;
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
        }
    };

    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    backend
        .presentation_geometry_control()
        .set_widescreen_mode(PresentationWidescreenMode::Classic);
    build_scene(&mut rdram);
    let lowered_classic = crate::hle::lower_display_list_with_presentation_hooks(
        KnownGraphicsUcode::F3dEx2,
        &rdram,
        &make_task(DL_ADDR),
        crate::OtherMode::POWER_ON,
        None,
        None,
    )
    .expect("lower 1-cycle fade scene");
    submit_raw_dpc_words(
        &mut backend,
        &mut session,
        &mut rdram,
        lowered_classic.rdp_words().to_vec(),
    );
    let classic_digest = sha256(&rdram);

    backend
        .presentation_geometry_control()
        .set_widescreen_mode(PresentationWidescreenMode::Wide16x9);
    build_scene(&mut rdram);
    let lowered_wide = crate::hle::lower_display_list_with_presentation_hooks(
        KnownGraphicsUcode::F3dEx2,
        &rdram,
        &make_task(DL_ADDR),
        crate::OtherMode::POWER_ON,
        None,
        None,
    )
    .expect("lower 1-cycle fade scene wide");
    backend.observe_raw_gfx_task(&rdram, &rsp_mem, &make_task(DL_ADDR));
    submit_raw_dpc_words(
        &mut backend,
        &mut session,
        &mut rdram,
        lowered_wide.rdp_words().to_vec(),
    );
    assert_eq!(
        sha256(&rdram),
        classic_digest,
        "16:9 Wide shadow HLE must keep guest RDRAM 100% bit-identical"
    );

    let field = present_and_wait_geometry(&mut backend, &rdram, 100);
    let geom = field.presentation_geometry().unwrap_or_else(|err| {
        panic!(
            "16:9 scene with MODELVIEW perspective + TEXEL0 + 1-cycle fade must render HD, \
             last_diag={:?}, err={err:?}",
            backend
                .presentation_geometry_control()
                .last_fallback_diagnostic()
        )
    });
    assert_eq!((geom.width(), geom.height()), (852, 480));
    let rgba = geom.rgba8();

    // 1. Overscan clear band `y = 14*2` (between clear y0=8 and fade y0=20)
    //    must be deep blue seamlessly across left wing, center, and right wing!
    let is_deep_blue = |p: [u8; 4]| p[0] < 24 && p[1] > 16 && p[1] < 64 && p[2] > 120;
    for x in [2u32, 50, 426, 800, 849] {
        let p = pixel_at(rgba, 852, x, 14 * 2);
        assert!(
            is_deep_blue(p),
            "overscan-inset clear must widen seamlessly to x={x}, got {p:?}"
        );
    }

    // 2. 1-cycle white fade `y = 100*2` must cover left wing, center, and right wing
    //    in bright white (never black 4:3 center or un-faded side wings!).
    let is_white = |p: [u8; 4]| p[0] > 220 && p[1] > 220 && p[2] > 220;
    for x in [4u32, 80, 426, 780, 848] {
        let p = pixel_at(rgba, 852, x, 100 * 2);
        assert!(
            is_white(p),
            "1-cycle full-screen white fade must cover x={x} in 16:9, got {p:?}"
        );
    }

    // 3. Partial red UI box `[24..72, 160..192]` must stay centered & unstretched!
    let is_red = |p: [u8; 4]| p[0] > 220 && p[1] < 32 && p[2] < 32;
    let red_box = bounding_box_matching(rgba, 852, 480, is_red).expect("red UI box visible");
    assert_eq!(
        red_box,
        ((24 + 53) * 2, 160 * 2, (72 + 53) * 2, 192 * 2),
        "partial 1-cycle FillRectangle UI box must stay centered and unstretched"
    );
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn widescreen_widens_tiled_ortho_skybox_seamlessly_and_preserves_hud() {
    let imem_bytes = [0x7fu8; RSP_MEMORY_BANK_SIZE];
    let mut rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        [0u8; RSP_MEMORY_BANK_SIZE],
        imem_bytes,
        1,
    ));
    let (mut backend, _session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend.admit_hle_imem_text(&imem_bytes, KnownGraphicsUcode::F3dEx2);

    let control = backend.presentation_geometry_control();
    control.set_scale(Some(PresentationGeometryScale::X2));
    control.set_msaa(PresentationMsaa::Off);

    const VTX_SKY_ADDR: u32 = 0x0008_2600;
    let build_scene = |rdram: &mut [u8]| {
        rdram.fill(0);
        write_viewport(rdram, VP_ADDR, 320, 240);
        let persp_row = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, -1.0, -1.0],
            [0.0, 0.0, -2.0, 0.0],
        ];
        let ortho_row = [
            [2.0 / 320.0, 0.0, 0.0, 0.0],
            [0.0, -2.0 / 240.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 0.0],
            [-1.0, 1.0, 0.0, 1.0],
        ];
        let identity_row = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        write_n64_mtx(rdram, MTX_PERSP_ADDR, persp_row);
        write_n64_mtx(rdram, MTX_ORTHO_ADDR, ortho_row);
        write_n64_mtx(rdram, MTX_ID_ADDR, identity_row);

        // 2x2 tiled ortho skybox overhanging [-16..336, -12..252] so outer tiles
        // are clipped by guest RSP FRUSTRATIO_1 into multi-triangle fans:
        // vertices are 3x3 grid at x in {-16, 160, 336}, y in {-12, 120, 252}.
        let sky_cyan = [0, 192, 248, 255];
        let xs = [-16i16, 160, 336];
        let ys = [-12i16, 120, 252];
        for (row, &y) in ys.iter().enumerate() {
            for (col, &x) in xs.iter().enumerate() {
                let idx = (row * 3 + col) as u32;
                write_vtx(rdram, VTX_SKY_ADDR + idx * 16, [x, y, 0], sky_cyan);
            }
        }

        // Perspective 3D red center triangle.
        let red = [248, 0, 0, 255];
        write_vtx(rdram, VTX_PERSP_ADDR, [0, 20, -100], red);
        write_vtx(rdram, VTX_PERSP_ADDR + 16, [-20, -20, -100], red);
        write_vtx(rdram, VTX_PERSP_ADDR + 32, [20, -20, -100], red);

        // Post-3D yellow 32x32 ortho HUD square at [20..52, 20..52].
        let yellow = [248, 248, 0, 255];
        write_vtx(rdram, VTX_ORTHO_ADDR, [20, 20, 0], yellow);
        write_vtx(rdram, VTX_ORTHO_ADDR + 16, [20, 52, 0], yellow);
        write_vtx(rdram, VTX_ORTHO_ADDR + 32, [52, 52, 0], yellow);
        write_vtx(rdram, VTX_ORTHO_ADDR + 48, [52, 20, 0], yellow);

        let mut dl: Vec<(u32, u32)> = Vec::new();
        push_cmd(&mut dl, 0xed << 24, ((320 * 4) << 12) | (240 * 4));
        push_cmd(&mut dl, (0xef << 24) | (3 << 20), 0);
        push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, Z_ADDR);
        push_cmd(&mut dl, 0xf7 << 24, 0xfffc_fffc);
        push_cmd(&mut dl, (0xf6 << 24) | ((319 * 4) << 12) | (239 * 4), 0);
        push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, FB_ADDR);
        push_cmd(&mut dl, 0xfe << 24, Z_ADDR);
        push_cmd(&mut dl, 0xf7 << 24, 0x0001_0001);
        push_cmd(&mut dl, (0xf6 << 24) | ((319 * 4) << 12) | (239 * 4), 0);

        push_cmd(&mut dl, (0xdc << 24) | (1 << 19) | 0x08, VP_ADDR);
        let shade_w0: u32 =
            (0xfc << 24) | (15 << 20) | (31 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 31;
        let shade_w1: u32 = (15 << 28)
            | (15 << 24)
            | (7 << 21)
            | (7 << 18)
            | (4 << 15)
            | (4 << 12)
            | (7 << 9)
            | (4 << 6)
            | (4 << 3)
            | 4;
        push_cmd(&mut dl, shade_w0, shade_w1);
        push_cmd(&mut dl, 0xef << 24, 0x0040_0000);
        push_cmd(&mut dl, 0xd9 << 24, 0x0020_0004);
        push_cmd(&mut dl, (0xda << 24) | 0x03, MTX_ID_ADDR);

        // Pre-3D tiled ortho skybox (4 tiles = 8 triangles)
        push_cmd(&mut dl, (0xda << 24) | 0x07, MTX_ORTHO_ADDR);
        push_cmd(&mut dl, (0x01 << 24) | (9 << 12) | (9 * 2), VTX_SKY_ADDR);
        for row in 0u32..2 {
            for col in 0u32..2 {
                let tl = (row * 3 + col) * 2;
                let tr = (row * 3 + col + 1) * 2;
                let bl = ((row + 1) * 3 + col) * 2;
                let br = ((row + 1) * 3 + col + 1) * 2;
                push_cmd(
                    &mut dl,
                    (0x06 << 24) | (tl << 16) | (bl << 8) | br,
                    (tl << 16) | (br << 8) | tr,
                );
            }
        }

        // Perspective 3D triangle
        push_cmd(&mut dl, (0xda << 24) | 0x07, MTX_PERSP_ADDR);
        push_cmd(&mut dl, (0x01 << 24) | (3 << 12) | (3 * 2), VTX_PERSP_ADDR);
        push_cmd(&mut dl, (0x05 << 24) | (2 << 8) | 4, 0);

        // Post-3D yellow HUD quad
        push_cmd(&mut dl, (0xda << 24) | 0x07, MTX_ORTHO_ADDR);
        push_cmd(&mut dl, (0x01 << 24) | (4 << 12) | (4 * 2), VTX_ORTHO_ADDR);
        push_cmd(&mut dl, (0x06 << 24) | (2 << 8) | 4, (4 << 8) | 6);

        // Overscan top & bottom 8px black letterbox bars
        push_cmd(&mut dl, (0xef << 24) | (3 << 20), 0);
        push_cmd(&mut dl, 0xf7 << 24, 0x0001_0001);
        push_cmd(&mut dl, (0xf6 << 24) | ((319 * 4) << 12) | (7 * 4), 0);
        push_cmd(
            &mut dl,
            (0xf6 << 24) | ((319 * 4) << 12) | (239 * 4),
            232 * 4,
        );

        push_cmd(&mut dl, 0xe9 << 24, 0);
        push_cmd(&mut dl, 0xdf << 24, 0);

        let mut view = RdramViewMut::from_storage(rdram);
        for (i, (w0, w1)) in dl.into_iter().enumerate() {
            let off = DL_ADDR + (i as u32) * 8;
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
        }
    };

    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    backend
        .presentation_geometry_control()
        .set_widescreen_mode(PresentationWidescreenMode::Classic);
    build_scene(&mut rdram);
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(DL_ADDR), 0)
            .expect("classic process_task ok"),
        FrameStatus::Complete
    );
    let classic_digest = sha256(&rdram);

    backend
        .presentation_geometry_control()
        .set_widescreen_mode(PresentationWidescreenMode::Wide16x9);
    build_scene(&mut rdram);
    assert_eq!(
        backend
            .process_task(&mut rdram, &mut rsp_mem, &make_task(DL_ADDR), 0)
            .expect("16:9 process_task ok"),
        FrameStatus::Complete
    );
    assert_eq!(sha256(&rdram), classic_digest);

    let field = present_and_wait_geometry(&mut backend, &rdram, 200);
    let geom = field
        .presentation_geometry()
        .expect("16:9 tiled skybox scene must render HD");
    assert_eq!((geom.width(), geom.height()), (852, 480));
    let rgba = geom.rgba8();

    // 1. Every pixel in both 16:9 wings inside `y in [8*2..232*2)` MUST be solid
    //    sky cyan with ZERO black gaps and ZERO 1px diagonal corner cracks!
    let is_sky = |p: [u8; 4]| p[0] < 16 && p[1] > 170 && p[2] > 220;
    for y in (8 * 2)..(232 * 2) {
        for x in (0..(53 * 2)).chain(((53 + 320) * 2)..852) {
            let p = pixel_at(rgba, 852, x, y);
            assert!(
                is_sky(p),
                "skybox wing pixel ({x}, {y}) must be seamless sky cyan, got {p:?}"
            );
        }
    }

    // 2. Top and bottom 8px letterbox bars widen cleanly edge-to-edge across 852px.
    let is_black = |p: [u8; 4]| p[0] < 8 && p[1] < 8 && p[2] < 8;
    for x in [0u32, 50, 426, 800, 851] {
        assert!(is_black(pixel_at(rgba, 852, x, 4)), "top bar at x={x}");
        assert!(is_black(pixel_at(rgba, 852, x, 476)), "bottom bar at x={x}");
    }

    // 3. Yellow HUD quad stays strictly centered and exact 32x32*2 unstretched!
    let is_yellow = |p: [u8; 4]| p[0] > 220 && p[1] > 220 && p[2] < 32;
    let hud = bounding_box_matching(rgba, 852, 480, is_yellow).expect("yellow HUD visible");
    assert_eq!(
        hud,
        ((20 + 53) * 2, 20 * 2, (52 + 53) * 2, 52 * 2),
        "post-3D ortho HUD must stay centered and unstretched above widened skybox"
    );
}

#[cfg(feature = "host-gpu-tests")]
#[test]
fn shadow_hle_widescreen_fallback_keeps_4x_hd_without_sd_drops() {
    // Unadmitted IMEM + public Nintendo SDK F3DEX2 banner in DMEM exercises the
    // real-play shadow-HLE + raw-DPC dual pipeline!
    let imem_bytes = [0x8au8; RSP_MEMORY_BANK_SIZE];
    let mut sdk_dmem = [0u8; RSP_MEMORY_BANK_SIZE];
    let banner = b"RSP Gfx ucode F3DEX         fifo 2.08  Nintendo.\0";
    sdk_dmem[0x138..0x138 + banner.len()].copy_from_slice(banner);
    let rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        sdk_dmem,
        imem_bytes,
        1,
    ));

    let (mut backend, mut session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.enable_presented_post_vi_field_delivery().unwrap();
    let control = backend.presentation_geometry_control();
    control.set_scale(Some(PresentationGeometryScale::X2));
    control.set_msaa(PresentationMsaa::Off);
    control.set_widescreen_mode(PresentationWidescreenMode::Wide16x9);

    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    let mut tick = 1u64;

    // Frame 1: shadow HLE observes 3D perspective scene while raw-DPC updates
    // `self.histories` -> serves 16:9 widened HD (852x480) WITHOUT wiping
    // raw-DPC `self.histories`!
    write_widescreen_test_scene(&mut rdram, true);
    let lowered_f1 = crate::hle::lower_display_list_with_presentation_hooks(
        KnownGraphicsUcode::F3dEx2,
        &rdram,
        &make_task(DL_ADDR),
        crate::OtherMode::POWER_ON,
        None,
        None,
    )
    .expect("lower 3D test scene");
    backend.observe_raw_gfx_task(&rdram, &rsp_mem, &make_task(DL_ADDR));
    submit_raw_dpc_words(
        &mut backend,
        &mut session,
        &mut rdram,
        lowered_f1.rdp_words().to_vec(),
    );
    let f1 = present_and_wait_geometry(&mut backend, &rdram, tick * 100);
    tick += 1;
    let g1 = f1
        .presentation_geometry()
        .expect("shadow-HLE 16:9 frame must render HD");
    assert_eq!((g1.width(), g1.height()), (852, 480));

    // Frame 2: non-clearing partial raw-DPC update on the SAME framebuffer
    // (simulating an unadmitted/pure-2D frame that does NOT do a full-target
    // clear). If Frame 1's shadow HLE had wiped `self.histories`, this partial
    // update would hit `Loss::NoGuestBytes` and drop to 1x SD! With shadow HLE
    // preserving raw-DPC histories, it falls back seamlessly to 4:3 HD (640x480).
    let partial_dl_words: Vec<(u32, u32)> = vec![
        (0xed << 24, ((320 * 4) << 12) | (240 * 4)),
        ((0xff << 24) | (2 << 19) | 319, FB_ADDR),
        ((0xef << 24) | (3 << 20), 0),
        (
            0xf7 << 24,
            (u32::from(pack_rgba5551(248, 128, 0, true)) << 16)
                | u32::from(pack_rgba5551(248, 128, 0, true)),
        ),
        (
            (0xf6 << 24) | ((99 * 4) << 12) | (59 * 4),
            ((20 * 4) << 12) | (20 * 4),
        ),
        (0xe9 << 24, 0),
        (0xdf << 24, 0),
    ];
    {
        let mut view = RdramViewMut::from_storage(&mut rdram);
        for (i, (w0, w1)) in partial_dl_words.into_iter().enumerate() {
            let off = DL_ADDR + (i as u32) * 8;
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
        }
    }
    let lowered_f2 = crate::hle::lower_display_list_with_presentation_hooks(
        KnownGraphicsUcode::F3dEx2,
        &rdram,
        &make_task(DL_ADDR),
        crate::OtherMode::POWER_ON,
        None,
        None,
    )
    .expect("lower partial fallback scene");
    // Shadow HLE observes this pure-2D task on the already-presented FB ->
    // drops the stale 3D widescreen pass without touching raw-DPC `histories`.
    backend.observe_raw_gfx_task(&rdram, &rsp_mem, &make_task(DL_ADDR));
    submit_raw_dpc_words(
        &mut backend,
        &mut session,
        &mut rdram,
        lowered_f2.rdp_words().to_vec(),
    );
    let f2 = present_and_wait_geometry(&mut backend, &rdram, tick * 100);
    let g2 = f2.presentation_geometry().unwrap_or_else(|err| {
        panic!(
            "16:9 -> 4:3 non-clearing fallback MUST stay 2x HD (zero SD drop!), last_diag={:?}, err={err:?}",
            backend
                .presentation_geometry_control()
                .last_fallback_diagnostic()
        )
    });
    assert_eq!((g2.width(), g2.height()), (640, 480));
}

#[cfg(feature = "host-gpu-tests")]
fn make_depth_raw_tri_words(
    left_major: bool,
    yh_px: i16,
    ym_px: i16,
    yl_px: i16,
    xh_px: i32,
    xm_px: i32,
    xl_px: i32,
    dxhdy_q16: i32,
    dxmdy_q16: i32,
    dxldy_q16: i32,
    z_int: i32,
) -> Vec<u32> {
    let edges = crate::wire_words::EdgeWords {
        lft: left_major,
        yl: crate::wire_words::line(yl_px),
        ym: crate::wire_words::line(ym_px),
        yh: crate::wire_words::line(yh_px),
        xh: crate::wire_words::px(xh_px),
        dxhdy: dxhdy_q16,
        xm: crate::wire_words::px(xm_px),
        dxmdy: dxmdy_q16,
        xl: crate::wire_words::px(xl_px),
        dxldy: dxldy_q16,
        ..crate::wire_words::EdgeWords::zeroed()
    };
    let mut words = edges.words(0, 0x09).to_vec();
    words.extend([(z_int << 16) as u32, 0, 0, 0]);
    words
}

/// B1 regression: in Classic 4x mode, an unpresented bank accumulating past
/// `MAX_DRAWS / 2` outside a persistent 4x diagonal triangle followed by a
/// fresh Z-clear + disjoint draw MUST NOT cut the bank and degrade the
/// persistent 4x diagonal triangle to a 1x guest seed (0 changed 4x pixels vs
/// the short-history single-fill reference).
#[cfg(feature = "host-gpu-tests")]
#[test]
fn classic_fresh_z_clear_preserves_persistent_4x_color_without_seed_degradation() {
    let run_case = |extra_fill_packets: usize, fills_per_packet: usize| -> Vec<u8> {
        let (mut backend, mut session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
        let _ = backend.create(&RenderConfig {
            width: 320,
            height: 240,
            tv_type: TvType::Ntsc,
        });
        backend.enable_presented_post_vi_field_delivery().unwrap();
        let control = backend.presentation_geometry_control();
        control.set_scale(Some(PresentationGeometryScale::X4));
        control.set_msaa(PresentationMsaa::Off);
        control.set_widescreen_mode(PresentationWidescreenMode::Classic);

        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        let set_scissor_full = || -> [u32; 2] { [0x2d00_0000, ((320 * 4) << 12) | (240 * 4)] };
        let set_img = |addr: u32| -> [u32; 2] { [(0x3f << 24) | (2 << 19) | 319, addr] };
        let set_fill_mode = || -> [u32; 2] { [(0x2f << 24) | (3 << 20), 0] };
        let set_fill_col = |word: u32| -> [u32; 2] { [0x3700_0000, word] };
        let fill_rect = |x0: u32, y0: u32, x1: u32, y1: u32| -> [u32; 2] {
            [
                (0x36 << 24) | ((x1 * 4) << 12) | (y1 * 4),
                ((x0 * 4) << 12) | (y0 * 4),
            ]
        };
        let set_prim_solid_z = |rgba: u32| -> Vec<u32> {
            vec![
                0x3e00_0000,
                Z_ADDR,
                (0x3f << 24) | (2 << 19) | 319,
                FB_ADDR,
                0x2f00_0000,
                0x0000_0030, // Z_CMP | Z_UPD, 1-cycle opaque
                0x3cff_ffff,
                0xfffd_f6db, // G_CC_PRIMITIVE in both cycles
                0x3a00_0000,
                rgba,
            ]
        };

        // Packet 1: clear Z + color, then draw a persistent red diagonal triangle
        // spanning x in [16..144], y in [16..208] (`dx/dy = 128/192 = 2/3`).
        let mut p1: Vec<u32> = Vec::new();
        p1.extend(set_scissor_full());
        p1.extend(set_img(Z_ADDR));
        p1.extend(set_fill_mode());
        p1.extend(set_fill_col(0xfffc_fffc));
        p1.extend(fill_rect(0, 0, 319, 239));
        p1.extend(set_img(FB_ADDR));
        p1.extend(set_fill_col(0x0001_0001));
        p1.extend(fill_rect(0, 0, 319, 239));
        p1.extend(set_prim_solid_z(0xff00_00ff));
        let diag_slope = (128i32 << 16) / 192;
        p1.extend(make_depth_raw_tri_words(
            true, 16, 208, 208, 16, 16, 144, 0, diag_slope, 0, 0x1000,
        ));
        p1.extend([0x2900_0000, 0]);
        submit_raw_dpc_words(&mut backend, &mut session, &mut rdram, p1);

        // Packets 2..(2 + extra_fill_packets): small 4x4 fills OUTSIDE the red
        // diagonal triangle (`[176..180, 16..20]`) pushing count past MAX_DRAWS / 2.
        let mut fill_pkt: Vec<u32> = Vec::new();
        fill_pkt.extend(set_scissor_full());
        fill_pkt.extend(set_img(FB_ADDR));
        fill_pkt.extend(set_fill_mode());
        fill_pkt.extend(set_fill_col(0x003f_003f));
        for _ in 0..fills_per_packet {
            fill_pkt.extend(fill_rect(176, 16, 179, 19));
        }
        fill_pkt.extend([0x2900_0000, 0]);
        for _ in 0..extra_fill_packets {
            submit_raw_dpc_words(&mut backend, &mut session, &mut rdram, fill_pkt.clone());
        }

        // Final packet: fresh Z-clear + green triangle ONLY over the right
        // quarter (`x in [240..312], y in [16..208]`), never touching the red
        // diagonal triangle on the left.
        let mut p_last: Vec<u32> = Vec::new();
        p_last.extend(set_scissor_full());
        p_last.extend(set_img(Z_ADDR));
        p_last.extend(set_fill_mode());
        p_last.extend(set_fill_col(0xfffc_fffc));
        p_last.extend(fill_rect(0, 0, 319, 239));
        p_last.extend(set_prim_solid_z(0x00ff_00ff));
        let right_slope = (72i32 << 16) / 192;
        p_last.extend(make_depth_raw_tri_words(
            true, 16, 208, 208, 240, 240, 312, 0, right_slope, 0, 0x1000,
        ));
        p_last.extend([0x2900_0000, 0]);
        submit_raw_dpc_words(&mut backend, &mut session, &mut rdram, p_last);

        let field = present_and_wait_geometry(&mut backend, &rdram, 100);
        let geom = field
            .presentation_geometry()
            .expect("Classic 4x scene must render HD");
        assert_eq!((geom.width(), geom.height()), (1280, 960));
        geom.rgba8().to_vec()
    };

    let ref_rgba = run_case(1, 1);
    let long_rgba = run_case(17, 250); // 4,250 fills = 8,500 draws > MAX_DRAWS / 2
    let changed_pixels = ref_rgba
        .chunks_exact(4)
        .zip(long_rgba.chunks_exact(4))
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(
        changed_pixels, 0,
        "fresh Z-clear must NOT silently degrade persistent Classic 4x diagonal color to 1x seed"
    );
}

/// B2 regression: when a bank nears `MAX_DRAWS` and a packet draws a farther
/// surface relying on inherited depth before an overflow fill pushes past
/// `MAX_DRAWS`, the replay MUST fail closed rather than cutting away the
/// prerequisite depth op and returning a silently corrupted HD image.
#[cfg(feature = "host-gpu-tests")]
#[test]
fn overflow_after_inherited_depth_draw_fails_closed_never_wrong_hd() {
    let run_case = |extra_fill_packets: usize, fills_per_packet: usize, tail_fills: usize| {
        let (mut backend, mut session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
        let _ = backend.create(&RenderConfig {
            width: 320,
            height: 240,
            tv_type: TvType::Ntsc,
        });
        backend.enable_presented_post_vi_field_delivery().unwrap();
        let control = backend.presentation_geometry_control();
        control.set_scale(Some(PresentationGeometryScale::X4));
        control.set_msaa(PresentationMsaa::Off);
        control.set_widescreen_mode(PresentationWidescreenMode::Classic);

        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        let set_scissor_full = || -> [u32; 2] { [0x2d00_0000, ((320 * 4) << 12) | (240 * 4)] };
        let set_img = |addr: u32| -> [u32; 2] { [(0x3f << 24) | (2 << 19) | 319, addr] };
        let set_fill_mode = || -> [u32; 2] { [(0x2f << 24) | (3 << 20), 0] };
        let set_fill_col = |word: u32| -> [u32; 2] { [0x3700_0000, word] };
        let fill_rect = |x0: u32, y0: u32, x1: u32, y1: u32| -> [u32; 2] {
            [
                (0x36 << 24) | ((x1 * 4) << 12) | (y1 * 4),
                ((x0 * 4) << 12) | (y0 * 4),
            ]
        };
        let set_prim_solid_z = |rgba: u32| -> Vec<u32> {
            vec![
                0x3e00_0000,
                Z_ADDR,
                (0x3f << 24) | (2 << 19) | 319,
                FB_ADDR,
                0x2f00_0000,
                0x0000_0030, // Z_CMP | Z_UPD
                0x3cff_ffff,
                0xfffd_f6db, // G_CC_PRIMITIVE
                0x3a00_0000,
                rgba,
            ]
        };

        // Packet 1: clear Z + color, draw near red foreground triangle at z = 0x1000.
        let mut p1: Vec<u32> = Vec::new();
        p1.extend(set_scissor_full());
        p1.extend(set_img(Z_ADDR));
        p1.extend(set_fill_mode());
        p1.extend(set_fill_col(0xfffc_fffc));
        p1.extend(fill_rect(0, 0, 319, 239));
        p1.extend(set_img(FB_ADDR));
        p1.extend(set_fill_col(0x0001_0001));
        p1.extend(fill_rect(0, 0, 319, 239));
        p1.extend(set_prim_solid_z(0xff00_00ff));
        let slope = (160i32 << 16) / 160;
        p1.extend(make_depth_raw_tri_words(
            true, 40, 200, 200, 40, 40, 200, 0, slope, 0, 0x1000,
        ));
        p1.extend([0x2900_0000, 0]);
        submit_raw_dpc_words(&mut backend, &mut session, &mut rdram, p1);

        // Middle packets: repeated small fills outside the triangle bringing
        // `bank.count` right below `MAX_DRAWS` (16,384).
        if extra_fill_packets > 0 && fills_per_packet > 0 {
            let mut fill_pkt: Vec<u32> = Vec::new();
            fill_pkt.extend(set_scissor_full());
            fill_pkt.extend(set_img(FB_ADDR));
            fill_pkt.extend(set_fill_mode());
            fill_pkt.extend(set_fill_col(0x003f_003f));
            for _ in 0..fills_per_packet {
                fill_pkt.extend(fill_rect(4, 4, 7, 7));
            }
            fill_pkt.extend([0x2900_0000, 0]);
            for _ in 0..extra_fill_packets {
                submit_raw_dpc_words(&mut backend, &mut session, &mut rdram, fill_pkt.clone());
            }
        }

        // Final packet: farther green surface at z = 0x4000 covering the red
        // triangle (depends on inherited depth z = 0x1000!) followed by tail fills.
        let mut p_last: Vec<u32> = Vec::new();
        p_last.extend(set_scissor_full());
        p_last.extend(set_prim_solid_z(0x00ff_00ff));
        p_last.extend(make_depth_raw_tri_words(
            true, 40, 200, 200, 40, 40, 200, 0, slope, 0, 0x4000,
        ));
        p_last.extend(set_img(FB_ADDR));
        p_last.extend(set_fill_mode());
        p_last.extend(set_fill_col(0x003f_003f));
        for _ in 0..tail_fills {
            p_last.extend(fill_rect(4, 4, 7, 7));
        }
        p_last.extend([0x2900_0000, 0]);
        submit_raw_dpc_words(&mut backend, &mut session, &mut rdram, p_last);

        let regs = make_vi_registers(FB_ADDR);
        let vi = ViPresentation {
            blanked: false,
            fade: None,
            repeat_line: false,
            noise_seed: 200,
            scanout: ViScanoutState::Registers(regs),
        };
        backend
            .present(PresentRequest::live(
                vi,
                PhysicalRdramRead::from_storage(&rdram),
            ))
            .expect("present ok");
        let PresentedPostViFieldAvailability::Ready(raw_field) =
            backend.take_presented_post_vi_field()
        else {
            panic!("expected Ready post-VI field");
        };
        let Ok(field) = backend.presentation_geometry_control().wait_for_field(
            &raw_field,
            backend.diagnostic_wait_timeout(std::time::Duration::from_secs(15)),
        ) else {
            return None;
        };
        field
            .presentation_geometry()
            .ok()
            .map(|g| (g.width(), g.height(), g.rgba8().to_vec()))
    };

    // Short-history reference: near red triangle occludes farther green triangle.
    let (rw, rh, ref_rgba) = run_case(1, 1, 1).expect("short-history scene must render 4x HD");
    let is_red = |p: [u8; 4]| p[0] > 200 && p[1] < 32 && p[2] < 32;
    let is_green = |p: [u8; 4]| p[0] < 32 && p[1] > 200 && p[2] < 32;
    let ref_red = (0..rh)
        .flat_map(|y| (0..rw).map(move |x| (x, y)))
        .filter(|&(x, y)| is_red(pixel_at(&ref_rgba, rw, x, y)))
        .count();
    let ref_green = (0..rh)
        .flat_map(|y| (0..rw).map(move |x| (x, y)))
        .filter(|&(x, y)| is_green(pixel_at(&ref_rgba, rw, x, y)))
        .count();
    assert!(ref_red > 150_000, "expected large red foreground, got {ref_red}");
    assert_eq!(ref_green, 0, "farther green surface must be depth-occluded");

    // Overflow case: Packet 1 (`count = 3`) + 32 packets x 255 fills (`+16,320`,
    // `count = 16,323 <= 16,384`) + final packet with farther green surface
    // (`count = 16,324`, relies on inherited depth z = 0x1000!) followed by 40
    // tail fills (`+80` -> `16,404 > MAX_DRAWS = 16,384`) MUST fail closed
    // (never cut away red's prerequisite depth and paint green over red!).
    assert!(
        run_case(32, 255, 40).is_none(),
        "overflow after an inherited-depth draw MUST fail closed (never return corrupted HD)"
    );
    // Just below MAX_DRAWS (`16,323 + 1 + 2 = 16,326 <= 16,384`) still renders
    // exact 4x HD with the near red foreground occluding the farther green surface.
    let (nw, nh, near_rgba) =
        run_case(32, 255, 1).expect("near-limit inherited-depth scene must stay 4x HD");
    let near_red = (0..nh)
        .flat_map(|y| (0..nw).map(move |x| (x, y)))
        .filter(|&(x, y)| is_red(pixel_at(&near_rgba, nw, x, y)))
        .count();
    let near_green = (0..nh)
        .flat_map(|y| (0..nw).map(move |x| (x, y)))
        .filter(|&(x, y)| is_green(pixel_at(&near_rgba, nw, x, y)))
        .count();
    assert_eq!(
        (near_red, near_green),
        (ref_red, 0),
        "near-limit inherited-depth scene must preserve exact red foreground occlusion"
    );
}

/// B3 regression: packed RGBA16 `SetFillColor(even << 16 | odd)` fills MUST
/// preserve exact guest even/odd column parity on 16:9 (odd `pad_left = 53`)
/// as well as 21:9 (even `pad_left = 120`), for both centered and full-width
/// widened packed fills.
#[cfg(feature = "host-gpu-tests")]
#[test]
fn widescreen_packed_rgba16_fill_preserves_even_odd_column_parity() {
    let imem_bytes = [0x8bu8; RSP_MEMORY_BANK_SIZE];
    let mut sdk_dmem = [0u8; RSP_MEMORY_BANK_SIZE];
    let banner = b"RSP Gfx ucode F3DEX         fifo 2.08  Nintendo.\0";
    sdk_dmem[0x138..0x138 + banner.len()].copy_from_slice(banner);
    let rsp_mem = RspMemory::from_snapshot(RspMemorySnapshot::from_complete_banks(
        sdk_dmem,
        imem_bytes,
        1,
    ));

    let (mut backend, mut session) = WgpuBackend::try_new().expect("WgpuBackend::try_new");
    let _ = backend.create(&RenderConfig {
        width: 320,
        height: 240,
        tv_type: TvType::Ntsc,
    });
    backend.enable_presented_post_vi_field_delivery().unwrap();
    let control = backend.presentation_geometry_control();
    control.set_scale(Some(PresentationGeometryScale::X2));
    control.set_msaa(PresentationMsaa::Off);

    let build_packed_scene = |rdram: &mut [u8]| {
        rdram.fill(0);
        write_viewport(rdram, VP_ADDR, 320, 240);
        let persp_row = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, -1.0, -1.0],
            [0.0, 0.0, -2.0, 0.0],
        ];
        let identity_row = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        write_n64_mtx(rdram, MTX_PERSP_ADDR, persp_row);
        write_n64_mtx(rdram, MTX_ID_ADDR, identity_row);
        write_vtx(rdram, VTX_PERSP_ADDR, [0, 25, -100], [200, 200, 200, 255]);
        write_vtx(rdram, VTX_PERSP_ADDR + 16, [-25, -25, -100], [200, 200, 200, 255]);
        write_vtx(rdram, VTX_PERSP_ADDR + 32, [25, -25, -100], [200, 200, 200, 255]);

        let mut dl: Vec<(u32, u32)> = Vec::new();
        push_cmd(&mut dl, 0xed << 24, ((320 * 4) << 12) | (240 * 4));
        push_cmd(&mut dl, (0xef << 24) | (3 << 20), 0);
        push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, FB_ADDR);
        push_cmd(&mut dl, 0xf7 << 24, 0x0001_0001);
        push_cmd(&mut dl, (0xf6 << 24) | ((319 * 4) << 12) | (239 * 4), 0);

        // One perspective triangle so widescreen activates.
        push_cmd(&mut dl, (0xdc << 24) | (1 << 19) | 0x08, VP_ADDR);
        let shade_w0: u32 =
            (0xfc << 24) | (15 << 20) | (31 << 15) | (7 << 12) | (7 << 9) | (15 << 5) | 31;
        let shade_w1: u32 = (15 << 28)
            | (15 << 24)
            | (7 << 21)
            | (7 << 18)
            | (4 << 15)
            | (4 << 12)
            | (7 << 9)
            | (4 << 6)
            | (4 << 3)
            | 4;
        push_cmd(&mut dl, shade_w0, shade_w1);
        push_cmd(&mut dl, 0xef << 24, 0x0040_0000);
        push_cmd(&mut dl, 0xd9 << 24, 0x0020_0004);
        push_cmd(&mut dl, (0xda << 24) | 0x03, MTX_ID_ADDR);
        push_cmd(&mut dl, (0xda << 24) | 0x07, MTX_PERSP_ADDR);
        push_cmd(&mut dl, (0x01 << 24) | (3 << 12) | (3 * 2), VTX_PERSP_ADDR);
        push_cmd(&mut dl, (0x05 << 24) | (2 << 8) | 4, 0);

        // 1. Centered packed RGBA16 fill on guest columns [24..40), y in [160..176):
        //    even = 0xf801 (red [255,0,0]), odd = 0x003f (blue [0,0,255]).
        push_cmd(&mut dl, (0xef << 24) | (3 << 20), 0);
        push_cmd(&mut dl, 0xf7 << 24, 0xf801_003f);
        push_cmd(
            &mut dl,
            (0xf6 << 24) | ((39 * 4) << 12) | (175 * 4),
            ((24 * 4) << 12) | (160 * 4),
        );

        // 2. Full-width widened packed RGBA16 fill on guest [0..320), y in [200..216):
        //    even = 0x07c1 (green [0,255,0]), odd = 0xffc1 (yellow [255,255,0]).
        push_cmd(&mut dl, 0xf7 << 24, 0x07c1_ffc1);
        push_cmd(
            &mut dl,
            (0xf6 << 24) | ((319 * 4) << 12) | (215 * 4),
            200 * 4,
        );

        push_cmd(&mut dl, 0xe9 << 24, 0);
        push_cmd(&mut dl, 0xdf << 24, 0);

        let mut view = RdramViewMut::from_storage(rdram);
        for (i, (w0, w1)) in dl.into_iter().enumerate() {
            let off = DL_ADDR + (i as u32) * 8;
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
        }
    };

    let is_red = |p: [u8; 4]| p[0] > 230 && p[1] < 16 && p[2] < 16;
    let is_blue = |p: [u8; 4]| p[0] < 16 && p[1] < 16 && p[2] > 230;
    let is_green = |p: [u8; 4]| p[0] < 16 && p[1] > 230 && p[2] < 16;
    let is_yellow = |p: [u8; 4]| p[0] > 230 && p[1] > 230 && p[2] < 16;

    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    for (idx, (mode, pad_left, wide_w)) in [
        (PresentationWidescreenMode::Wide16x9, 53u32, 426u32),
        (PresentationWidescreenMode::Ultra21x9, 120u32, 560u32),
    ]
    .into_iter()
    .enumerate()
    {
        backend
            .presentation_geometry_control()
            .set_widescreen_mode(mode);
        build_packed_scene(&mut rdram);
        let lowered = crate::hle::lower_display_list_with_presentation_hooks(
            KnownGraphicsUcode::F3dEx2,
            &rdram,
            &make_task(DL_ADDR),
            crate::OtherMode::POWER_ON,
            None,
            None,
        )
        .expect("lower packed fill scene");
        backend.observe_raw_gfx_task(&rdram, &rsp_mem, &make_task(DL_ADDR));
        submit_raw_dpc_words(
            &mut backend,
            &mut session,
            &mut rdram,
            lowered.rdp_words().to_vec(),
        );
        let field = present_and_wait_geometry(&mut backend, &rdram, (idx as u64 + 1) * 300);
        let geom = field
            .presentation_geometry()
            .expect("widescreen packed RGBA16 fill scene must render HD");
        assert_eq!((geom.width(), geom.height()), (wide_w * 2, 480));
        let rgba = geom.rgba8();

        // Centered packed fill: guest col 24 (even) = red, guest col 25 (odd) = blue!
        let p_even = pixel_at(rgba, wide_w * 2, (24 + pad_left) * 2, 168 * 2);
        let p_odd = pixel_at(rgba, wide_w * 2, (25 + pad_left) * 2, 168 * 2);
        assert!(
            is_red(p_even),
            "{mode:?}: guest even col 24 must be red (0xf801), got {p_even:?}"
        );
        assert!(
            is_blue(p_odd),
            "{mode:?}: guest odd col 25 must be blue (0x003f), got {p_odd:?}"
        );

        // Widened packed fill: guest col 0 (even) = green, guest col 1 (odd) = yellow!
        let w_even = pixel_at(rgba, wide_w * 2, pad_left * 2, 208 * 2);
        let w_odd = pixel_at(rgba, wide_w * 2, (pad_left + 1) * 2, 208 * 2);
        assert!(
            is_green(w_even),
            "{mode:?}: widened guest even col 0 must be green (0x07c1), got {w_even:?}"
        );
        assert!(
            is_yellow(w_odd),
            "{mode:?}: widened guest odd col 1 must be yellow (0xffc1), got {w_odd:?}"
        );

        // Expanded wing col 0 continues exact alternating parity (`wx = 0` ->
        // guest col `-pad_left`: odd when pad_left=53 => yellow, even when pad_left=120 => green).
        let wing_0 = pixel_at(rgba, wide_w * 2, 0, 208 * 2);
        if pad_left & 1 != 0 {
            assert!(
                is_yellow(wing_0),
                "{mode:?}: expanded left-wing col 0 (odd relative to guest col 0) must be yellow, got {wing_0:?}"
            );
        } else {
            assert!(
                is_green(wing_0),
                "{mode:?}: expanded left-wing col 0 (even relative to guest col 0) must be green, got {wing_0:?}"
            );
        }
    }
}

/// Regression: `LoadBlock` (`0x33`) commits new `(high_s, high_t)` tile
/// dimensions onto its target tile slot (`tmem/wire.rs::decode_tmem_command_for_hle`).
/// Both Direct HLE and Shadow HLE MUST invalidate `WidescreenBatchJoiner`'s
/// cached tile table on `0x33` so a subsequent draw on that tile observes the
/// updated `(high_s, high_t)` instead of stale cached dimensions.
#[test]
fn load_block_invalidates_widescreen_tile_cache_in_direct_and_shadow_hle() {
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    let tex_px = pack_rgba5551(248, 128, 64, true);
    {
        let mut view = RdramViewMut::from_storage(&mut rdram);
        for i in 0..(16u32 * 16) {
            view.write_u16(RdramAddr::from_offset(TEX_HUD_ADDR + i * 2), tex_px);
        }
    }

    let mut dl: Vec<(u32, u32)> = Vec::new();
    // SetScissor [0..320, 0..240], SetColorImage FB_ADDR, Copy mode
    push_cmd(&mut dl, 0xed << 24, ((320 * 4) << 12) | (240 * 4));
    push_cmd(&mut dl, (0xff << 24) | (2 << 19) | 319, FB_ADDR);
    push_cmd(&mut dl, (0xef << 24) | (2 << 20), 0);

    // Load texture into tile 0 with SetTileSize (0, 0, 15<<2, 15<<2) -> high_s=60, high_t=60.
    push_cmd(&mut dl, (0xfd << 24) | (2 << 19) | 15, TEX_HUD_ADDR);
    push_cmd(&mut dl, (0xf5 << 24) | (2 << 19) | (4 << 9), 0);
    push_cmd(&mut dl, 0xf2 << 24, ((15 * 4) << 12) | (15 * 4));

    // First TextureRectangle on tile 0 at [16..32, 16..32].
    push_cmd(
        &mut dl,
        (0xe4 << 24) | ((31 * 4) << 12) | (31 * 4),
        ((16 * 4) << 12) | (16 * 4),
    );
    push_cmd(&mut dl, 0xe1 << 24, 0);
    push_cmd(&mut dl, 0xf1 << 24, (4096 << 16) | 1024);

    // LoadSync (0xe6) -> LoadBlock (0xf3) on the SAME tile 0 with lrs=63, dxt=512:
    // commits new tile dimensions (high_s = 63, high_t = 512) without SetTileSize!
    push_cmd(&mut dl, 0xe6 << 24, 0);
    push_cmd(&mut dl, 0xf3 << 24, (63 << 12) | 512);

    // Second TextureRectangle on tile 0 at [48..64, 16..32].
    push_cmd(
        &mut dl,
        (0xe4 << 24) | ((63 * 4) << 12) | (31 * 4),
        ((48 * 4) << 12) | (16 * 4),
    );
    push_cmd(&mut dl, 0xe1 << 24, 0);
    push_cmd(&mut dl, 0xf1 << 24, (4096 << 16) | 1024);

    push_cmd(&mut dl, 0xe9 << 24, 0);
    push_cmd(&mut dl, 0xdf << 24, 0);

    {
        let mut view = RdramViewMut::from_storage(&mut rdram);
        for (i, (w0, w1)) in dl.into_iter().enumerate() {
            let off = DL_ADDR + (i as u32) * 8;
            view.write_u32(RdramAddr::from_offset(off), w0);
            view.write_u32(RdramAddr::from_offset(off + 4), w1);
        }
    }

    let lowered = crate::hle::lower_display_list_with_presentation_hooks(
        KnownGraphicsUcode::F3dEx2,
        &rdram,
        &make_task(DL_ADDR),
        crate::OtherMode::POWER_ON,
        None,
        Some(crate::hle::widescreen::HleWidescreenRecorder::new()),
    )
    .expect("lowering succeeds");

    let assert_texrect_tile_dims = |label: &str, pass: &crate::hle::widescreen::PendingWidescreenPass| {
        let dims: Vec<(u32, u32, u32, u32)> = pass
            .replay_pass
            .ops
            .iter()
            .filter_map(|op| match op {
                crate::hle::widescreen::WidescreenReplayOp::Non3dDraw {
                    retrieved, tiles, ..
                } => {
                    let t0 = tiles.expect("texrect carries tile table").table[0];
                    Some((
                        retrieved.tile_binding.high_s,
                        retrieved.tile_binding.high_t,
                        t0.high_s,
                        t0.high_t,
                    ))
                }
                _ => None,
            })
            .collect();
        // Two texrects x 2 triangles = 4 Non3dDraw ops.
        assert_eq!(dims.len(), 4, "{label}: expected 4 texrect triangle ops");
        assert_eq!(
            dims[0],
            (60, 60, 60, 60),
            "{label}: first texrect must observe initial SetTileSize (60, 60)"
        );
        assert_eq!(
            dims[1],
            (60, 60, 60, 60),
            "{label}: first texrect tri 2 must observe initial SetTileSize (60, 60)"
        );
        assert_eq!(
            dims[2],
            (63, 512, 63, 512),
            "{label}: second texrect after LoadBlock MUST observe updated (high_s=63, high_t=512)"
        );
        assert_eq!(
            dims[3],
            (63, 512, 63, 512),
            "{label}: second texrect tri 2 after LoadBlock MUST observe updated (high_s=63, high_t=512)"
        );
    };

    let rdp_state = crate::RdpState::default();
    let phys_tmem = crate::tmem::PhysicalTmemState::try_new().expect("PhysicalTmemState::try_new");
    let extent = crate::TriangleTargetExtent {
        width: 320,
        height: 240,
    };

    // 1. Direct HLE path (`build_hle_rdp_batches` via `execute_lowered_display_list_inner`).
    let direct = crate::hle::execute::execute_lowered_display_list_inner(
        &lowered,
        &rdram,
        &rdp_state,
        &phys_tmem,
        None,
        extent,
        None,
        None,
        crate::hle::execute::MAX_HLE_STAGED_BYTES,
    )
    .expect("direct HLE execution succeeds");
    let direct_ws = direct
        .pending_widescreen
        .expect("direct HLE produces pending widescreen pass");
    assert_texrect_tile_dims("direct HLE", &direct_ws);

    // 2. Shadow HLE path (`extract_presentation_passes_readonly`).
    let (_prov, shadow_ws) = crate::hle::execute::extract_presentation_passes_readonly(
        &lowered,
        &rdram,
        &rdp_state,
        &phys_tmem,
        extent,
    )
    .expect("shadow HLE extraction succeeds");
    let shadow_ws = shadow_ws.expect("shadow HLE produces pending widescreen pass");
    assert_texrect_tile_dims("shadow HLE", &shadow_ws);
}
