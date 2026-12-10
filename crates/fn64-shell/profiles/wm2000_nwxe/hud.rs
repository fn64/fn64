//! NWXE submits five cached clock rectangles followed by four orthographic
//! health-meter matrices in the match HUD task.
//!
//! Geometry anchoring for 4:3, 16:9 widescreen, and 21:9 ultrawide delegates
//! to the reusable declarative primitive in `crate::hud_anchor`. Because this
//! hook mutates guest RDRAM (display-list rectangles and packed `Mtx` entries),
//! its [`TitleHudProfile`] is classified as [`HudHookScope::GuestMatrixMutation`]
//! (`SettingScope::Simulation`).

use crate::hud_anchor::{
    anchor_ortho_projection, anchor_rdp_texrect, n64_mtx_element_word_writes, rdram_word,
    read_n64_mtx_element, HudAnchor, HudCanvas, HudHookScope, HudRect, HudRectDecl, SafeAreaInsets,
    TitleHudProfile, N64_MTX_ONE,
};
use crate::video_config::CameraAspect;
use fn64_cpu_runtime::{Rdram, RecompContext, RecompFunc};
use std::cell::Cell;

const CLOCK_OBJECTS: usize = 0x0015_5470;
const OBJECT_STRIDE: usize = 0xdc;
const RECT: usize = 0x90;
const HUD_UCODE: u32 = 0x8003_9570;
// The two observed command buffers are 0x2930 bytes apart. A malformed
// descriptor must never turn a HUD lookup into a scan of the whole RDRAM.
const COMMAND_BUFFER_BYTES: usize = 0x2930;

const WM2000_CLOCK_RECTS: [HudRectDecl; 5] = [
    clock_decl("clock-digit-0", 204),
    clock_decl("clock-digit-1", 219),
    clock_decl("clock-colon", 232),
    clock_decl("clock-digit-2", 245),
    clock_decl("clock-digit-3", 260),
];

const fn clock_decl(id: &'static str, x: u32) -> HudRectDecl {
    HudRectDecl {
        id,
        rect: HudRect::from_u32(x, 208, 16, 16),
        anchor: HudAnchor::Bottom,
        safe_area: SafeAreaInsets::NONE,
        // NWXE emits integral rectangles. Keep that contract for the write
        // journal when centering a glyph would otherwise yield a quarter pixel.
        snap_integral_pixels: true,
    }
}

pub const HUD_PROFILE: TitleHudProfile = TitleHudProfile {
    title_key: "wm2000-nwxe",
    canvas: HudCanvas::NTSC_480X240,
    scope: HudHookScope::GuestMatrixMutation,
    rects: &WM2000_CLOCK_RECTS,
};

thread_local! {
    static CLOCK_SUBMITTED: Cell<bool> = const { Cell::new(false) };
    static WIDE_METERS: Cell<Option<[usize; 4]>> = const { Cell::new(None) };
}

pub(super) fn intercept(vram: u32) -> Option<RecompFunc> {
    match vram {
        0x8003_1cc0 => Some(load_task),
        0x8003_3140 => Some(swap_buffer),
        _ => None,
    }
}

fn physical(pointer: u32) -> Option<usize> {
    match pointer >> 24 {
        0 | 0x80 | 0xa0 => Some((pointer & 0x00ff_ffff) as usize),
        _ => None,
    }
}

fn rectangle(index: usize, aspect: CameraAspect) -> [u32; 3] {
    let decl = &WM2000_CLOCK_RECTS[index];
    anchor_rdp_texrect(
        HUD_PROFILE.canvas,
        decl.rect,
        decl.anchor,
        aspect,
        decl.safe_area,
        (0x0400, 0x0400),
        decl.snap_integral_pixels,
    )
    .as_array()
}

fn submitted_clock(bytes: &[u8], task: usize) -> Option<([usize; 5], usize)> {
    if rdram_word(bytes, task)? != 1 || rdram_word(bytes, task + 16)? != HUD_UCODE {
        return None;
    }
    let start = physical(rdram_word(bytes, task + 48)?)?;
    let size = rdram_word(bytes, task + 52)? as usize;
    let commands = bytes.get(start..start.checked_add(size)?)?;
    if start % 8 != 0 || size % 8 != 0 || !(13 * 8..=COMMAND_BUFFER_BYTES).contains(&size) {
        return None;
    }
    let mut lists = [0; 5];
    for (i, list) in lists.iter_mut().enumerate() {
        let object = CLOCK_OBJECTS + i * OBJECT_STRIDE;
        *list = physical(rdram_word(bytes, object + 16)?)?;
        if *list == 0 || *list % 8 != 0 {
            return None;
        }
        let at = *list + RECT;
        let actual = [
            rdram_word(bytes, at)?,
            rdram_word(bytes, at + 4)?,
            rdram_word(bytes, at + 20)?,
        ];
        let matches_known_aspect = CameraAspect::ALL
            .into_iter()
            .any(|aspect| actual == rectangle(i, aspect));
        if !matches_known_aspect
            || rdram_word(bytes, at + 8)? != 0xe100_0000
            || rdram_word(bytes, at + 12)? != 0xfff0_fff0
            || rdram_word(bytes, at + 16)? != 0xf100_0000
        {
            return None;
        }
    }
    // The clock display lists survive scene changes. Only a root that calls
    // all five in the measured draw order can identify a submitted clock.
    let first = (0..=commands.len() - 13 * 8).step_by(8).find(|&offset| {
        lists.iter().enumerate().all(|(i, list)| {
            let at = offset + i * 24;
            rdram_word(commands, at) == Some(0xde00_0000)
                && rdram_word(commands, at + 4) == Some(*list as u32)
        })
    })?;
    Some((lists, start + first + 13 * 8))
}

fn prepare_clock(mem: &mut Rdram, lists: [usize; 5], aspect: CameraAspect) {
    for (i, list) in lists.into_iter().enumerate() {
        let at = list + RECT;
        let words = rectangle(i, aspect);
        for (offset, value) in [0, 4, 20].into_iter().zip(words) {
            if rdram_word(mem.as_slice(), at + offset) != Some(value) {
                mem.store_w(0x8000_0000 | (at + offset) as u64, value);
            }
        }
    }
}

fn meter_projection(bytes: &[u8], matrix: usize) -> Option<CameraAspect> {
    let native = anchor_ortho_projection(
        HUD_PROFILE.canvas,
        HudAnchor::SafeArea,
        CameraAspect::Original,
        SafeAreaInsets::NONE,
    );
    for (index, expected) in [
        (1, 0),
        (2, 0),
        (3, 0),
        (4, 0),
        (5, native.m5_y_scale),
        (6, 0),
        (7, 0),
        (8, 0),
        (9, 0),
        (11, 0),
        (13, native.m13_y_translation),
        (15, N64_MTX_ONE),
    ] {
        if read_n64_mtx_element(bytes, matrix, index)? != expected {
            return None;
        }
    }
    let horizontal = (
        read_n64_mtx_element(bytes, matrix, 0)?,
        read_n64_mtx_element(bytes, matrix, 12)?,
    );
    CameraAspect::ALL.into_iter().find(|&aspect| {
        let proj = anchor_ortho_projection(
            HUD_PROFILE.canvas,
            HudAnchor::SafeArea,
            aspect,
            SafeAreaInsets::NONE,
        );
        horizontal == (proj.m0_x_scale, proj.m12_x_translation)
    })
}

fn submitted_meters(bytes: &[u8], task: usize, start: usize) -> Option<[usize; 4]> {
    let root = physical(rdram_word(bytes, task + 48)?)?;
    let len = rdram_word(bytes, task + 52)? as usize;
    let end = root.checked_add(len)?;
    if end.checked_sub(start)? != 4 * 24 + 16 {
        return None;
    }
    let mut matrices = [0; 4];
    for (i, matrix) in matrices.iter_mut().enumerate() {
        let group = start + i * 24;
        if rdram_word(bytes, group)? != 0xdc38_000e
            || rdram_word(bytes, group + 8)? != 0xdb0c_0000
            || rdram_word(bytes, group + 12)? != 0x0001_0000
            || rdram_word(bytes, group + 16)? != 0xde00_0000
        {
            return None;
        }
        *matrix = physical(rdram_word(bytes, group + 4)?)?;
        if *matrix == 0 || *matrix % 8 != 0 {
            return None;
        }
        meter_projection(bytes, *matrix)?;
    }
    (rdram_word(bytes, end - 16)? == 0xe900_0000
        && rdram_word(bytes, end - 16 + 4)? == 0
        && rdram_word(bytes, end - 8)? == 0xdf00_0000
        && rdram_word(bytes, end - 4)? == 0)
        .then_some(matrices)
}

fn prepare_meters(mem: &mut Rdram, matrices: [usize; 4], aspect: CameraAspect) {
    let target = anchor_ortho_projection(
        HUD_PROFILE.canvas,
        HudAnchor::SafeArea,
        aspect,
        SafeAreaInsets::NONE,
    );
    for matrix in matrices {
        // The game reuses the packed matrices in alternating banks. Restore
        // only a still-recognizable meter matrix when a later task takes over.
        let Some(current) = meter_projection(mem.as_slice(), matrix) else {
            continue;
        };
        if current == aspect {
            continue;
        }
        for (index, value) in [(0, target.m0_x_scale), (12, target.m12_x_translation)] {
            let writes = n64_mtx_element_word_writes(mem.as_slice(), matrix, index, value)
                .expect("meter matrix validated by meter_projection");
            for (at, packed) in writes.into_iter().flatten() {
                mem.store_w(0x8000_0000 | at as u64, packed);
            }
        }
    }
}

fn load_task(ctx: &mut RecompContext, mem: &mut Rdram) {
    if let Some(matrices) = WIDE_METERS.take() {
        prepare_meters(mem, matrices, CameraAspect::Original);
    }
    if let Some(task) = physical(ctx.r_u32(4)) {
        let bytes = mem.as_slice();
        if let Some((lists, start)) = submitted_clock(bytes, task) {
            if let Some(matrices) = submitted_meters(bytes, task, start) {
                let aspect = crate::widescreen::active_aspect();
                prepare_clock(mem, lists, aspect);
                prepare_meters(mem, matrices, aspect);
                if aspect != CameraAspect::Original {
                    WIDE_METERS.set(Some(matrices));
                }
                CLOCK_SUBMITTED.set(true);
            }
        }
    }
    fn64_abi::recompiled::os_sp_task_load(ctx, mem);
}

fn swap_buffer(ctx: &mut RecompContext, mem: &mut Rdram) {
    let submitted = CLOCK_SUBMITTED.replace(false);
    let target = ctx.r_u32(4) & 0x1fff_ffff;
    let origin = match target {
        0x0038_f800 | 0x003c_7c00 => Some(target + 960),
        0x0038_fbc0 | 0x003c_7fc0 => Some(target),
        _ => None,
    };
    crate::widescreen::record_swap(origin.unwrap_or(target), submitted && origin.is_some());
    fn64_abi::recompiled::os_vi_swap_buffer(ctx, mem);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm2000_hud_profile_validates_across_all_aspects_and_modes() {
        HUD_PROFILE.validate();
    }

    #[test]
    fn clock_requires_all_five_submitted_lists_and_restores_original_texture_steps() {
        let mut data = vec![0u8; CLOCK_OBJECTS + OBJECT_STRIDE * 5];
        let task = 0x100;
        let root = 0x200;
        let lists = [0x1000, 0x1200, 0x1400, 0x1600, 0x1800];
        let put = |data: &mut [u8], at: usize, val: u32| {
            data[at..at + 4].copy_from_slice(&val.to_ne_bytes());
        };
        put(&mut data, task, 1);
        put(&mut data, task + 16, HUD_UCODE);
        put(&mut data, task + 48, 0x8000_0000 | root as u32);
        put(&mut data, task + 52, 13 * 8);
        for (i, list) in lists.iter().copied().enumerate() {
            put(
                &mut data,
                CLOCK_OBJECTS + i * OBJECT_STRIDE + 16,
                0x8000_0000 | list as u32,
            );
            put(&mut data, root + 24 * i, 0xde00_0000);
            put(&mut data, root + 24 * i + 4, list as u32);
            let [r, l, step] = rectangle(i, CameraAspect::Original);
            for (off, cmd) in [r, l, 0xe100_0000, 0xfff0_fff0, 0xf100_0000, step]
                .into_iter()
                .enumerate()
            {
                put(&mut data, list + RECT + off * 4, cmd);
            }
        }
        let original = data.clone();
        assert_eq!(submitted_clock(&data, task), Some((lists, root + 13 * 8)));
        prepare_clock(&mut Rdram::new(&mut data), lists, CameraAspect::Widescreen);
        assert_eq!(rdram_word(&data, lists[0] + RECT), Some(0xe438_4380));
        assert_eq!(rdram_word(&data, lists[0] + RECT + 4), Some(0x0035_4340));
        assert_eq!(rdram_word(&data, lists[0] + RECT + 20), Some(0x0555_0400));
        for (i, left) in [213, 224, 234, 244, 255].into_iter().enumerate() {
            let at = lists[i] + RECT;
            assert_eq!((rdram_word(&data, at + 4).unwrap() >> 12) & 0xfff, left * 4);
            assert_eq!(
                (rdram_word(&data, at).unwrap() >> 12) & 0xfff,
                (left + 12) * 4
            );
        }
        assert_eq!(submitted_clock(&data, task), Some((lists, root + 13 * 8)));

        prepare_clock(&mut Rdram::new(&mut data), lists, CameraAspect::Ultrawide);
        assert_eq!(rdram_word(&data, lists[0] + RECT + 20), Some(0x0700_0400));
        assert_eq!(submitted_clock(&data, task), Some((lists, root + 13 * 8)));

        prepare_clock(&mut Rdram::new(&mut data), lists, CameraAspect::Original);
        assert_eq!(data, original);
        put(&mut data, root + 24 * 2, 0);
        assert_eq!(submitted_clock(&data, task), None);
        put(&mut data, root + 24 * 2, 0xde00_0000);
        put(&mut data, lists[4] + RECT + 12, 0);
        assert_eq!(submitted_clock(&data, task), None);
    }

    #[test]
    fn submitted_meters_change_only_horizontal_projection_and_restore_original_bytes() {
        let mut bytes = vec![0; 2048];
        let task = 128;
        let start = 256;
        let matrices = [512, 640, 768, 896];
        let set = |bytes: &mut [u8], at: usize, value: u32| {
            bytes[at..at + 4].copy_from_slice(&value.to_ne_bytes());
        };
        set(&mut bytes, task + 48, start as u32);
        set(&mut bytes, task + 52, 4 * 24 + 16);
        for (i, matrix) in matrices.iter().copied().enumerate() {
            let group = start + i * 24;
            for (n, value) in [
                0xdc38_000e,
                matrix as u32,
                0xdb0c_0000,
                0x10000,
                0xde00_0000,
                1600,
            ]
            .into_iter()
            .enumerate()
            {
                set(&mut bytes, group + n * 4, value);
            }
            // Z values are independent of the title-specific screen projection.
            for (index, value) in [
                (0, 273_i32),
                (5, -546),
                (10, 12345),
                (12, -65536),
                (13, 65536),
                (14, -33333),
                (15, 65536),
            ] {
                let at = matrix + (index / 2) * 4;
                let shift = if index % 2 == 0 { 16 } else { 0 };
                for (offset, half) in [(at, (value as u32) >> 16), (at + 32, value as u32 & 0xffff)]
                {
                    let current = rdram_word(&bytes, offset).unwrap();
                    set(&mut bytes, offset, current | (half << shift));
                }
            }
        }
        set(&mut bytes, start + 96, 0xe900_0000);
        set(&mut bytes, start + 104, 0xdf00_0000);
        let native = bytes.clone();
        assert_eq!(submitted_meters(&bytes, task, start), Some(matrices));
        prepare_meters(
            &mut Rdram::new(&mut bytes),
            matrices,
            CameraAspect::Widescreen,
        );
        assert_eq!(submitted_meters(&bytes, task, start), Some(matrices));
        for matrix in matrices {
            for index in 0..16 {
                let expected = match index {
                    0 => 204,
                    12 => -49152,
                    _ => read_n64_mtx_element(&native, matrix, index).unwrap(),
                };
                assert_eq!(read_n64_mtx_element(&bytes, matrix, index), Some(expected));
            }
        }
        prepare_meters(
            &mut Rdram::new(&mut bytes),
            matrices,
            CameraAspect::Ultrawide,
        );
        assert_eq!(submitted_meters(&bytes, task, start), Some(matrices));
        for matrix in matrices {
            for index in 0..16 {
                let expected = match index {
                    0 => 156,
                    12 => -37449,
                    _ => read_n64_mtx_element(&native, matrix, index).unwrap(),
                };
                assert_eq!(read_n64_mtx_element(&bytes, matrix, index), Some(expected));
            }
        }
        prepare_meters(
            &mut Rdram::new(&mut bytes),
            matrices,
            CameraAspect::Original,
        );
        assert_eq!(bytes, native);
        set(&mut bytes, matrices[1] + 4, 1);
        assert_eq!(submitted_meters(&bytes, task, start), None);
        set(&mut bytes, matrices[1] + 4, 0);
        set(&mut bytes, start + 24 + 8, 0);
        assert_eq!(submitted_meters(&bytes, task, start), None);
    }
}
