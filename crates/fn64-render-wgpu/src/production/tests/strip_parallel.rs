//! Production packet differential against the per-command CPU executor.

use super::*;
use crate::production::color::{strip_parallel_band_drains, with_strip_parallel_disabled};
use crate::targets::DepthCell;
use crate::wire_words::{
    line, passthrough_combine, px, set_prim_color, EdgeWords, D_SLOT_PRIMITIVE,
};

const WIDTH: u32 = 48;
const HEIGHT: u32 = 39;
const COLOR: u32 = 0x20000;
const Z: u32 = 0x60000;
const LIMIT: u32 = 0x100000;
const WRITE_Z: u32 = 0x0050_4224;
const TEST_Z: u32 = 0x0050_4214;

#[derive(Debug, PartialEq, Eq)]
struct Output {
    colors: Vec<(ColorTargetKey, Vec<u8>, Vec<u8>)>,
    depth: Vec<(u32, Vec<DepthCell>)>,
    writes: Vec<CompletedWrite>,
    payloads: Vec<Arc<[u8]>>,
}

fn execute(words: &[u32], width: u32, height: u32, z_images: &[u32]) -> (Output, Duration) {
    let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
    backend.disable_gpu_triangle_draw_for_test();
    backend.resize(width, height);
    let capture = full_sync_capture_in_layout(words.to_vec(), LIMIT);
    let planned = backend.plan_raw_dpc(session.plan_request(capture)).unwrap();
    let reads = DeferredGuestReadCapture::new(
        planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                let range = read.range();
                let bytes = (range.start().get()..range.end())
                    .map(|i| (i ^ (i >> 8)) as u8)
                    .collect();
                CapturedGuestRead::try_new(*read, bytes).unwrap()
            })
            .collect(),
    );
    let bound = session.finalize_and_submit(planned, reads).unwrap();
    let submission = bound.submission();
    let start = Instant::now();
    let prepared = backend.execute_raw_dpc(bound).unwrap();
    let time = start.elapsed();
    let writes = backend.staged_guest_render_target_writes(submission);
    let committed = session
        .commit_guest_render_target_writes(prepared, writes.clone())
        .unwrap();
    let payloads = backend.committed_guest_render_target_bytes(submission);
    assert_eq!(writes.len(), payloads.len());
    let mut fabric = admitted_fabric();
    let token = fabric.pending_dpc_submission().unwrap().token;
    let ready = fabric.prepare_dpc_commit(token).unwrap();
    backend.publish_raw_dpc(session.seal_publication(committed, ready).unwrap());
    let registry = backend.color_targets.as_ref().unwrap();
    let colors = registry
        .residents()
        .iter()
        .map(|r| {
            (
                r.key(),
                r.device_bytes().device_bytes().to_vec(),
                r.coverage().cells().to_vec(),
            )
        })
        .collect();
    let depth = z_images
        .iter()
        .filter_map(|&addr| {
            registry
                .depth_at(addr)
                .map(|(_, cells)| (addr, cells.to_vec()))
        })
        .collect();
    (
        Output {
            colors,
            depth,
            writes,
            payloads,
        },
        time,
    )
}

fn compare(words: &[u32], z_images: &[u32], drains: u64) -> Output {
    let run = || execute(words, WIDTH, HEIGHT, z_images).0;
    let before = strip_parallel_band_drains();
    let serial = with_strip_parallel_disabled(run);
    assert_eq!(strip_parallel_band_drains(), before);
    let parallel = run();
    assert_eq!(parallel, serial);
    assert_eq!(strip_parallel_band_drains() - before, drains);
    parallel
}

fn scissor(x: u32, y: u32, right: u32, bottom: u32) -> [u32; 2] {
    [
        word(0x2d, (x << 14) | (y << 2)),
        (right << 14) | (bottom << 2),
    ]
}

fn clear(words: &mut Vec<u32>, address: u32, width: u32, height: u32, value: u32) {
    words.extend(scissor(0, 0, width, height));
    words.extend(fill_cycle_other_mode(0));
    words.extend([word(SET_COLOR_IMAGE, (2 << 19) | (width - 1)), address]);
    words.extend(set_fill_color(value));
    words.extend(fill_rectangle(0, 0, width - 1, height - 1));
}

fn triangle(words: &mut Vec<u32>, width: u32, height: u32, mode: u32, z: u32, color: u32) {
    let (low, high) = passthrough_combine(D_SLOT_PRIMITIVE);
    words.extend([word(SET_OTHER_MODE, 0x0008_ac00), mode]);
    words.extend(set_combine(low, high));
    words.extend([word(0x2e, 0), (z << 16) | 8]);
    words.extend(set_prim_color(0, 0, color));
    words.extend(
        EdgeWords {
            lft: true,
            yl: line(height as i16),
            ym: line(height as i16),
            yh: line(1),
            xl: px(width as i32 - 1),
            xh: px(1),
            xm: px(width as i32 - 1),
            ..EdgeWords::zeroed()
        }
        .words(0, RAW_TRIANGLE_BASE_EDGE),
    );
}

fn scene(z_addr: u32) -> Vec<u32> {
    let mut words = Vec::new();
    clear(&mut words, COLOR, WIDTH, HEIGHT, 0x0001_0001);
    words.extend([word(0x3e, 0), z_addr]);
    triangle(&mut words, WIDTH, HEIGHT, WRITE_Z, 0x4000, 0xff00_00ff);
    words.extend(scissor(4, 3, WIDTH - 4, HEIGHT - 2));
    triangle(
        &mut words,
        WIDTH,
        HEIGHT,
        WRITE_Z | TEST_Z,
        0x2000,
        0x00ff_00ff,
    );
    triangle(&mut words, WIDTH, HEIGHT, TEST_Z, 0x7000, 0x0000_ffff);
    words
}

#[test]
fn prior_target_draws_finish_before_switch_and_full_sync() {
    for sync in [false, true] {
        let mut words = scene(Z);
        if sync {
            words.extend([word(FULL_SYNC, 0), 0]);
        }
        clear(
            &mut words,
            if sync { COLOR } else { COLOR + 0x2000 },
            WIDTH,
            HEIGHT,
            0x3333_3333,
        );
        let output = compare(&words, &[Z], 1);
        assert!(output.depth[0].1.iter().any(|d| d.is_drawn()));
        assert!(output.payloads.last().unwrap().iter().all(|&b| b == 0x33));
        assert!(output.payloads[0].windows(2).any(|w| w == [0x07, 0xc1]));
    }
}

#[test]
fn depth_prefix_ends_before_inside_or_between_bands() {
    for pixels in [1, WIDTH * 9, WIDTH * 18 + 7, WIDTH * HEIGHT - 3] {
        let address = LIMIT - 2 * pixels;
        let output = compare(&scene(address), &[address], 1);
        assert_eq!(output.depth[0].1.len(), pixels as usize);
        assert!(!output.depth[0].1[0].is_drawn());
        assert_eq!(
            output.depth[0].1.iter().any(|d| d.is_drawn()),
            pixels > WIDTH + 1
        );
    }
}

#[test]
fn aliased_z_switches_and_fill_split_draw_order() {
    let mut words = scene(Z);
    let offset_z = Z + WIDTH * 6;
    words.extend([word(0x3e, 0), offset_z]);
    triangle(&mut words, WIDTH, HEIGHT, WRITE_Z, 0x1000, 0xffff_00ff);
    triangle(&mut words, WIDTH, HEIGHT, TEST_Z, 0x3000, 0x0000_ffff);
    words.extend([word(0x3e, 0), Z]);
    for _ in 0..2 {
        triangle(&mut words, WIDTH, HEIGHT, TEST_Z, 0x1800, 0xff00_ffff);
    }
    words.extend(fill_cycle_other_mode(0));
    words.extend(set_fill_color(0x5555_5555));
    words.extend(fill_rectangle(7, 11, 35, 26));
    for alpha in [0x00, 0x80, 0xff] {
        // AA, IM_RD, CVG_X_ALPHA, FORCE_BL and primitive Z compare.
        triangle(
            &mut words,
            WIDTH,
            HEIGHT,
            TEST_Z | 0x1048,
            0x0800,
            0x0800_ff00 | alpha,
        );
    }
    clear(&mut words, COLOR + 0x2000, WIDTH, HEIGHT, 0x3333_3333);
    let output = compare(&words, &[Z, offset_z], 4);
    assert_eq!(output.depth.len(), 2);
    let shared = (WIDTH * 3) as usize;
    assert_eq!(
        &output.depth[0].1[shared..],
        &output.depth[1].1[..output.depth[1].1.len() - shared]
    );
}

#[test]
fn copy_and_blend_observe_distinct_tmem_prefixes_and_short_read_only_z() {
    let address = LIMIT - 2 * (WIDTH * 20 + 6);
    let mut words = Vec::new();
    clear(&mut words, COLOR, WIDTH, HEIGHT, 0x5555_5555);
    words.extend([word(0x3e, 0), address]);
    for (source, left, right) in [(0x200, 1, 28), (COLOR, 22, 46)] {
        // The second load aliases the color target. Both executors must
        // sample its captured bytes, never a live mutable band.
        words.extend(set_texture_image(0, 2, 8, source));
        words.extend(set_tile(0, 2, 0));
        words.extend(load_sync());
        words.extend([word(LOAD_BLOCK, 0), 63 << 12]);
        words.extend(set_tile_size_words(0, 28, 28));
        words.extend(set_other_mode(2, 0));
        words.extend(set_combine(0, 0));
        let mut rect = texrect_words_at(0, left, 1, right, HEIGHT - 2);
        rect[3] = 0;
        words.extend(rect);
    }
    words.extend(scissor(6, 6, WIDTH - 5, HEIGHT - 4));
    words.extend([word(SET_OTHER_MODE, 0x0008_ac00), 0x0050_4a54]);
    words.extend(set_combine(0x00ff_ffff, 0xffff_f3f8));
    words.extend([word(0x2e, 0), 0x2000_0008]);
    words.extend(set_prim_color(0, 0, 0xffff_ff80));
    words.extend(texrect_words_at(0, 2, 3, WIDTH - 2, HEIGHT - 1));
    let output = compare(&words, &[address], 1);
    assert!(output.depth.is_empty(), "compare must not publish Z");
    let bytes = &output.colors[0].1;
    let row = 2 * WIDTH as usize * 2;
    assert_ne!(&bytes[row + 8..row + 10], &bytes[row + 80..row + 82]);
}

#[test]
fn rgba32_field_scissors_keep_absolute_row_parity() {
    for field in [2, 3] {
        let mut words = Vec::new();
        words.extend(scissor(0, 0, WIDTH, HEIGHT));
        words.extend(fill_cycle_other_mode(0));
        words.extend([word(SET_COLOR_IMAGE, (3 << 19) | (WIDTH - 1)), COLOR]);
        words.extend(set_fill_color(0x1234_56ff));
        words.extend(fill_rectangle(0, 0, WIDTH - 1, HEIGHT - 1));
        let [upper, lower] = scissor(2, 3, WIDTH - 2, HEIGHT - 3);
        words.extend([upper, lower | (field << 24)]);
        words.extend([word(0x3e, 0), Z]);
        for i in 0..4 {
            let first = words.len();
            triangle(
                &mut words,
                WIDTH,
                HEIGHT,
                WRITE_Z,
                0x4000 - i * 0x100,
                0xff00_00ff,
            );
            words[first] |= (i % 2) << 20; // alternate one and two cycles
        }
        clear(&mut words, COLOR + 0x2000, WIDTH, HEIGHT, 0x3333_3333);
        let output = compare(&words, &[Z], 1);
        for y in 0..HEIGHT {
            let written = (3..HEIGHT - 3).contains(&y) && y % 2 == field % 2;
            assert_eq!(
                output.depth[0].1[(y * WIDTH + 3) as usize].is_drawn(),
                written
            );
        }
    }
}

#[test]
fn inline_short_z_segments_keep_the_same_origin_and_unmapped_tail() {
    let z = LIMIT - 2 * (WIDTH * 7 + 11);
    for height in [5, 14] {
        let mut words = Vec::new();
        clear(&mut words, COLOR, WIDTH, HEIGHT, 0x1111_1111);
        words.extend([word(0x3e, 0), z]);
        words.extend(scissor(2, 4, WIDTH - 1, height + 4));
        for _ in 0..4 {
            triangle(&mut words, WIDTH, HEIGHT, WRITE_Z, 0x4000, 0xff00_00ff);
        }
        let output = compare(&words, &[z], 0);
        let cells = &output.depth[0].1;
        assert!(!cells[(WIDTH * 4 + 1) as usize].is_drawn());
        assert!(cells.last().unwrap().is_drawn());
    }
}

#[test]
#[ignore = "release microbenchmark, run alone with --ignored --nocapture"]
fn benchmark_prior_depth_draws() {
    const W: u32 = 320;
    const H: u32 = 240;
    let mut words = Vec::new();
    clear(&mut words, COLOR, W, H, 0x0001_0001);
    words.extend([word(0x3e, 0), Z]);
    for i in 0..12 {
        let mode = if i == 0 { WRITE_Z } else { WRITE_Z | TEST_Z };
        triangle(
            &mut words,
            W,
            H,
            mode,
            0x7000 - i * 0x400,
            0xaa00_00ff | (i << 16),
        );
    }
    clear(&mut words, 0xa0000, W, H, 0x3333_3333);
    let run = || execute(&words, W, H, &[Z]);
    let mut serial = Vec::new();
    let mut parallel = Vec::new();
    let mut participants = 0;
    for i in 0..13 {
        let before = strip_parallel_band_drains();
        let ((expected, single), (actual, multi)) = if i % 2 == 0 {
            (with_strip_parallel_disabled(run), run())
        } else {
            let par = run();
            (with_strip_parallel_disabled(run), par)
        };
        assert_eq!(strip_parallel_band_drains() - before, 1);
        assert_eq!(actual, expected);
        if i > 1 {
            serial.push(single);
            parallel.push(multi);
            participants = participants.max(crate::production::color::STRIP_PARTICIPANTS.get());
        }
    }
    serial.sort();
    parallel.sort();
    assert_eq!(participants, crate::targets::band_pool::BAND_THREADS + 1);
    eprintln!("12 draws at {W}x{H}, 11 paired medians, {participants} threads, serial {:?}, strips {:?}, speedup {:.2}x", serial[5], parallel[5], serial[5].as_secs_f64() / parallel[5].as_secs_f64());
}
