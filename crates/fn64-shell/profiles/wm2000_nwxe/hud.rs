//! NWXE submits five cached clock rectangles followed by four orthographic
//! health-meter matrices in the match HUD task.

use fn64_cpu_runtime::{Rdram, RecompContext, RecompFunc};
use std::cell::Cell;

const CLOCK_X: [u32; 5] = [204, 219, 232, 245, 260];
const CLOCK_OBJECTS: usize = 0x0015_5470;
const OBJECT_STRIDE: usize = 0xdc;
const RECT: usize = 0x90;
const HUD_UCODE: u32 = 0x8003_9570;
// The two observed command buffers are 0x2930 bytes apart. A malformed
// descriptor must never turn a HUD lookup into a scan of the whole RDRAM.
const COMMAND_BUFFER_BYTES: usize = 0x2930;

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

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn physical(pointer: u32) -> Option<usize> {
    match pointer >> 24 {
        0 | 0x80 | 0xa0 => Some((pointer & 0x00ff_ffff) as usize),
        _ => None,
    }
}

// The RDP rectangle uses quarter-pixel screen coordinates and 5.10 texture steps.
fn rectangle(x: u32, wide: bool) -> [u32; 3] {
    let (left, width, step) = if wide {
        // NWXE emits integral rectangles. Keep that contract for the write
        // journal when centering a glyph would otherwise yield a quarter pixel.
        ((240 + 3 * x + 2) & !3, 48, 0x0555_0400)
    } else {
        (4 * x, 64, 0x0400_0400)
    };
    [
        0xe400_0380 | ((left + width) << 12),
        (left << 12) | 0x340,
        step,
    ]
}

fn submitted_clock(bytes: &[u8], task: usize) -> Option<([usize; 5], usize)> {
    if word(bytes, task)? != 1 || word(bytes, task + 16)? != HUD_UCODE {
        return None;
    }
    let start = physical(word(bytes, task + 48)?)?;
    let size = word(bytes, task + 52)? as usize;
    let commands = bytes.get(start..start.checked_add(size)?)?;
    if start % 8 != 0 || size % 8 != 0 || !(13 * 8..=COMMAND_BUFFER_BYTES).contains(&size) {
        return None;
    }
    let mut lists = [0; 5];
    for (i, list) in lists.iter_mut().enumerate() {
        let object = CLOCK_OBJECTS + i * OBJECT_STRIDE;
        *list = physical(word(bytes, object + 16)?)?;
        if *list == 0 || *list % 8 != 0 {
            return None;
        }
        let at = *list + RECT;
        let actual = [
            word(bytes, at)?,
            word(bytes, at + 4)?,
            word(bytes, at + 20)?,
        ];
        if (actual != rectangle(CLOCK_X[i], false) && actual != rectangle(CLOCK_X[i], true))
            || word(bytes, at + 8)? != 0xe100_0000
            || word(bytes, at + 12)? != 0xfff0_fff0
            || word(bytes, at + 16)? != 0xf100_0000
        {
            return None;
        }
    }
    // The clock display lists survive scene changes. Only a root that calls
    // all five in the measured draw order can identify a submitted clock.
    let first = (0..=commands.len() - 13 * 8).step_by(8).find(|&offset| {
        lists.iter().enumerate().all(|(i, list)| {
            let at = offset + i * 24;
            word(commands, at) == Some(0xde00_0000) && word(commands, at + 4) == Some(*list as u32)
        })
    })?;
    Some((lists, start + first + 13 * 8))
}

fn prepare_clock(mem: &mut Rdram, lists: [usize; 5], wide: bool) {
    for (list, x) in lists.into_iter().zip(CLOCK_X) {
        let at = list + RECT;
        let words = rectangle(x, wide);
        for (offset, value) in [0, 4, 20].into_iter().zip(words) {
            if word(mem.as_slice(), at + offset) != Some(value) {
                mem.store_w(0x8000_0000 | (at + offset) as u64, value);
            }
        }
    }
}

// A packed N64 matrix stores eight words of signed integer pairs, then
// eight words of fractional pairs, in row-major order.
fn matrix_element(bytes: &[u8], matrix: usize, index: usize) -> Option<i32> {
    let at = matrix + (index / 2) * 4;
    let shift = if index % 2 == 0 { 16 } else { 0 };
    let int = word(bytes, at)? >> shift;
    let fraction = (word(bytes, at + 32)? >> shift) & 0xffff;
    Some(((int << 16) | fraction) as i32)
}

const ONE: i32 = 1 << 16;

fn meter_projection(bytes: &[u8], matrix: usize) -> Option<bool> {
    for (index, expected) in [
        (1, 0),
        (2, 0),
        (3, 0),
        (4, 0),
        (5, -2 * ONE / 240),
        (6, 0),
        (7, 0),
        (8, 0),
        (9, 0),
        (11, 0),
        (13, ONE),
        (15, ONE),
    ] {
        if matrix_element(bytes, matrix, index)? != expected {
            return None;
        }
    }
    let horizontal = (
        matrix_element(bytes, matrix, 0)?,
        matrix_element(bytes, matrix, 12)?,
    );
    if horizontal == (2 * ONE / 480, -ONE) {
        Some(false)
    } else if horizontal == (2 * ONE / 640, -3 * ONE / 4) {
        Some(true)
    } else {
        None
    }
}

fn submitted_meters(bytes: &[u8], task: usize, start: usize) -> Option<[usize; 4]> {
    let root = physical(word(bytes, task + 48)?)?;
    let len = word(bytes, task + 52)? as usize;
    let end = root.checked_add(len)?;
    if end.checked_sub(start)? != 4 * 24 + 16 {
        return None;
    }
    let mut matrices = [0; 4];
    for (i, matrix) in matrices.iter_mut().enumerate() {
        let group = start + i * 24;
        if word(bytes, group)? != 0xdc38_000e
            || word(bytes, group + 8)? != 0xdb0c_0000
            || word(bytes, group + 12)? != 0x0001_0000
            || word(bytes, group + 16)? != 0xde00_0000
        {
            return None;
        }
        *matrix = physical(word(bytes, group + 4)?)?;
        if *matrix == 0 || *matrix % 8 != 0 {
            return None;
        }
        meter_projection(bytes, *matrix)?;
    }
    (word(bytes, end - 16)? == 0xe900_0000
        && word(bytes, end - 16 + 4)? == 0
        && word(bytes, end - 8)? == 0xdf00_0000
        && word(bytes, end - 4)? == 0)
        .then_some(matrices)
}

fn prepare_meters(mem: &mut Rdram, matrices: [usize; 4], wide: bool) {
    let x_scale = if wide { 2 * ONE / 640 } else { 2 * ONE / 480 };
    let x_translation = if wide { -3 * ONE / 4 } else { -ONE };
    for matrix in matrices {
        // The game reuses the packed matrices in alternating banks. Restore
        // only a still-recognizable wide meter when a later task takes over.
        if meter_projection(mem.as_slice(), matrix) != Some(!wide) {
            continue;
        }
        for (offset, value) in [(32, x_scale), (56, x_translation)] {
            let at = matrix + offset;
            let packed = word(mem.as_slice(), at).unwrap();
            mem.store_w(
                0x8000_0000 | at as u64,
                ((value as u32) << 16) | (packed & 0xffff),
            );
        }
    }
}

fn load_task(ctx: &mut RecompContext, mem: &mut Rdram) {
    if let Some(matrices) = WIDE_METERS.take() {
        prepare_meters(mem, matrices, false);
    }
    if let Some(task) = physical(ctx.r_u32(4)) {
        let bytes = mem.as_slice();
        if let Some((lists, start)) = submitted_clock(bytes, task) {
            if let Some(matrices) = submitted_meters(bytes, task, start) {
                let wide = crate::widescreen::camera_wide();
                prepare_clock(mem, lists, wide);
                prepare_meters(mem, matrices, wide);
                if wide {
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
            let [r, l, step] = rectangle(CLOCK_X[i], false);
            for (off, cmd) in [r, l, 0xe100_0000, 0xfff0_fff0, 0xf100_0000, step]
                .into_iter()
                .enumerate()
            {
                put(&mut data, list + RECT + off * 4, cmd);
            }
        }
        let original = data.clone();
        assert_eq!(submitted_clock(&data, task), Some((lists, root + 13 * 8)));
        prepare_clock(&mut Rdram::new(&mut data), lists, true);
        assert_eq!(word(&data, lists[0] + RECT), Some(0xe438_4380));
        assert_eq!(word(&data, lists[0] + RECT + 4), Some(0x0035_4340));
        assert_eq!(word(&data, lists[0] + RECT + 20), Some(0x0555_0400));
        for (i, left) in [213, 224, 234, 244, 255].into_iter().enumerate() {
            let at = lists[i] + RECT;
            assert_eq!((word(&data, at + 4).unwrap() >> 12) & 0xfff, left * 4);
            assert_eq!((word(&data, at).unwrap() >> 12) & 0xfff, (left + 12) * 4);
        }
        assert_eq!(submitted_clock(&data, task), Some((lists, root + 13 * 8)));
        prepare_clock(&mut Rdram::new(&mut data), lists, false);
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
                    let current = word(&bytes, offset).unwrap();
                    set(&mut bytes, offset, current | (half << shift));
                }
            }
        }
        set(&mut bytes, start + 96, 0xe900_0000);
        set(&mut bytes, start + 104, 0xdf00_0000);
        let native = bytes.clone();
        assert_eq!(submitted_meters(&bytes, task, start), Some(matrices));
        prepare_meters(&mut Rdram::new(&mut bytes), matrices, true);
        assert_eq!(submitted_meters(&bytes, task, start), Some(matrices));
        for matrix in matrices {
            for index in 0..16 {
                let expected = match index {
                    0 => 204,
                    12 => -49152,
                    _ => matrix_element(&native, matrix, index).unwrap(),
                };
                assert_eq!(matrix_element(&bytes, matrix, index), Some(expected));
            }
        }
        prepare_meters(&mut Rdram::new(&mut bytes), matrices, false);
        assert_eq!(bytes, native);
        set(&mut bytes, matrices[1] + 4, 1);
        assert_eq!(submitted_meters(&bytes, task, start), None);
        set(&mut bytes, matrices[1] + 4, 0);
        set(&mut bytes, start + 24 + 8, 0);
        assert_eq!(submitted_meters(&bytes, task, start), None);
    }
}
