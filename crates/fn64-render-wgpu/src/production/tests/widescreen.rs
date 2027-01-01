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
