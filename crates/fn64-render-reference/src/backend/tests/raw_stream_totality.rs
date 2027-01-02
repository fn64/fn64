//! A guest can point the DP at any bytes, so decoding and rasterizing a raw
//! stream must be total: it draws, or it returns a `RenderError`. It never
//! unwinds into the host.

use crate::backend::*;
use fn64_render::{RawDpcBackend, RenderBackend, RenderConfig, RenderError};

const RDRAM_BYTES: usize = 0x4000;
const COLOR_IMAGE: u32 = 0x1000;
const DEPTH_IMAGE: u32 = 0x2000;
const TEXTURE: u32 = 0x3000;

const COLOR: [u32; 2] = [0xff10_000f, COLOR_IMAGE];
const FULL_SYNC: [u32; 2] = [0xe900_0000, 0];
const ONE_CYCLE: u32 = 0xef00_0cf0;
/// Both combiner cycles output TEXEL0.
const TEXEL0: [u32; 2] = [0xfcff_ffff, 0xffff_f3f9];

/// SplitMix64, so the corpus is the same on every host and every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn word(&mut self) -> u32 {
        (self.next() >> 32) as u32
    }

    fn below(&mut self, bound: u32) -> u32 {
        self.word() % bound
    }

    fn one_in(&mut self, odds: u32) -> bool {
        self.below(odds) == 0
    }

    fn pick<T: Copy>(&mut self, options: &[T]) -> T {
        options[self.below(options.len() as u32) as usize]
    }
}

fn color_image(rng: &mut Rng) -> [u32; 2] {
    // RGBA16, RGBA32, I8 and CI8 are drawable. The rest only latch.
    let descriptor = if rng.one_in(8) {
        rng.below(32)
    } else {
        rng.pick(&[0x02, 0x03, 0x11, 0x09])
    };
    let address = match rng.below(40) {
        0 => rng.word(),
        1 => RDRAM_BYTES as u32 - 16,
        _ => COLOR_IMAGE,
    };
    [0xff00_0000 | descriptor << 19 | 15, address]
}

fn other_modes(rng: &mut Rng) -> [u32; 2] {
    let cycle = rng.pick(&[0, 0, 1, 1, 2, 3]);
    let convert = if rng.one_in(8) {
        rng.below(8)
    } else {
        rng.pick(&[0, 5, 6])
    };
    // Dither, key, filter, TLUT, LOD, detail and perspective bits.
    let features = if rng.one_in(3) { rng.word() & 0x001f_f1f0 } else { 0x0000_00f0 };
    let high = 0xef00_0000 | cycle << 20 | features | convert << 9;
    let low = match rng.below(4) {
        0 => rng.word(),
        1 => rng.word() & 0xffff_0003,
        2 => 0x34 | rng.below(4),
        _ => rng.below(4),
    };
    [high, low]
}

/// Mostly tile 0, so loads and primitives usually agree.
fn tile(rng: &mut Rng) -> u32 {
    if rng.one_in(4) {
        rng.below(8)
    } else {
        0
    }
}

fn texture_load(rng: &mut Rng, words: &mut Vec<u32>) {
    let (format, size) = if rng.one_in(3) {
        (rng.below(6), rng.below(4))
    } else {
        rng.pick(&[(0, 2), (0, 3), (3, 1), (4, 1), (4, 0)])
    };
    let tile = tile(rng);
    let tmem = rng.pick(&[0, 0, 0x40, 0x100, 0x1ff]);
    let line = rng.pick(&[1, 2, 8]);
    words.extend([0xfd00_0000 | format << 21 | size << 19 | 7, TEXTURE]);
    words.extend([
        0xf500_0000 | format << 21 | size << 19 | line << 9 | tmem,
        tile << 24 | rng.word() & 0x00ff_ffff,
    ]);
    match rng.below(4) {
        0 => words.extend([0xf300_0000, tile << 24 | rng.below(64) << 12 | 0x800]),
        1 if tmem >= 0x100 => words.extend([0xf000_0000, tile << 24 | rng.below(64) << 14]),
        _ => words.extend([0xf400_0000, tile << 24 | 28 << 12 | rng.below(8) << 2]),
    }
    words.extend([0xf200_0000, tile << 24 | 28 << 12 | 28]);
}

fn triangle(rng: &mut Rng, words: &mut Vec<u32>) {
    let opcode = 0x08 + rng.below(8);
    let wild = rng.one_in(6);
    let coefficient = |rng: &mut Rng| {
        if wild {
            rng.word()
        } else {
            rng.word() & 0x0003_ffff
        }
    };
    let yh = rng.below(24);
    let ym = yh + rng.below(24);
    let yl = ym + rng.below(24);
    let left_major = rng.below(2);
    words.extend([
        opcode << 24 | left_major << 23 | rng.below(8) << 19 | tile(rng) << 16 | yl,
        ym << 16 | yh,
    ]);
    // XL, XH, XM: the major edge H bounds the side the flag names.
    let edges = if left_major == 1 { [12, 0, 12] } else { [0, 12, 0] };
    for edge in edges {
        let x = edge << 16;
        words.extend([x, if wild { rng.word() } else { rng.word() & 0xffff }]);
    }
    let blocks = [(4, 16), (2, 16), (1, 4)];
    for (_, count) in blocks.into_iter().filter(|(bit, _)| opcode & bit != 0) {
        for _ in 0..count {
            words.push(coefficient(rng));
        }
    }
}

fn rectangle(rng: &mut Rng, words: &mut Vec<u32>) {
    let (ulx, uly) = (rng.below(32), rng.below(32));
    let (lrx, lry) = (ulx + rng.below(40), uly + rng.below(40));
    let bounds = [lrx << 12 | lry, ulx << 12 | uly];
    if rng.one_in(3) {
        words.extend([0xf600_0000 | bounds[0], bounds[1]]);
        return;
    }
    let opcode = rng.pick(&[0xe4u32, 0xe5]);
    let step = rng.pick(&[0x1000_0400, 0x0400_0400, 0x0000_0000]);
    words.extend([
        opcode << 24 | bounds[0],
        tile(rng) << 24 | bounds[1],
        rng.word() & 0x01ff_01ff,
        step,
    ]);
}

fn stream(rng: &mut Rng) -> Vec<u32> {
    let mut words = Vec::new();
    if !rng.one_in(16) {
        words.extend(color_image(rng));
    }
    if !rng.one_in(4) {
        words.extend([0xfe00_0000, DEPTH_IMAGE]);
        words.extend([0xee00_0000, rng.word()]);
    }
    // Modes persist across streams. Without a reset, one reserved mode would
    // refuse every stream after it.
    if !rng.one_in(4) {
        words.extend([ONE_CYCLE, 0]);
        words.extend(TEXEL0);
        texture_load(rng, &mut words);
    }
    for _ in 0..1 + rng.below(6) {
        match rng.below(12) {
            0 | 1 => words.extend(other_modes(rng)),
            2 => words.extend([0xfc00_0000 | rng.word() & 0x00ff_ffff, rng.word()]),
            3 | 4 => texture_load(rng, &mut words),
            5..=7 => triangle(rng, &mut words),
            8 | 9 => rectangle(rng, &mut words),
            10 => words.extend(color_image(rng)),
            // Any command at all, every operand bit random.
            _ => {
                let first = rng.word();
                let width = fn64_render::raw_rdp_command_width((first >> 24) as u8).unwrap();
                words.push(first);
                words.extend((1..width / 4).map(|_| rng.word()));
            }
        }
    }
    triangle(rng, &mut words);
    words.extend([0xe900_0000, 0]);
    words
}

fn submit(
    backend: &mut ReferenceBackend,
    rdram: &mut [u8],
    words: &[u32],
) -> Result<(), RenderError> {
    for (bytes, word) in rdram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *bytes = word.to_ne_bytes();
    }
    let end = (words.len() * 4) as u32;
    backend
        .process_rdp_commands(rdram, 0, end, 0, true)
        .map(|_| ())
}

fn backend() -> ReferenceBackend {
    let mut backend = ReferenceBackend::new().with_f3dex2();
    backend.create(&RenderConfig::ntsc(16, 12)).unwrap();
    backend
}

fn random_bytes(rng: &mut Rng, count: usize) -> Vec<u8> {
    (0..count / 8)
        .flat_map(|_| rng.next().to_ne_bytes())
        .collect()
}

#[test]
fn forty_thousand_random_raw_streams_never_panic_the_host() {
    const STREAMS: u32 = 40_000;
    // Streams on one backend share its latched images, tiles and TMEM.
    const STREAMS_PER_BACKEND: u32 = 100;
    let mut rng = Rng(0x464e_3634_2d36_3231);
    let mut panics = std::collections::BTreeMap::<String, u32>::new();
    let (mut drawn, mut rejected) = (0u32, 0u32);
    for _ in 0..STREAMS / STREAMS_PER_BACKEND {
        let mut backend = backend();
        let mut rdram = random_bytes(&mut rng, RDRAM_BYTES);
        for _ in 0..STREAMS_PER_BACKEND {
            let words = stream(&mut rng);
            // Fresh pixels, or a repeated color reads as an undrawn image.
            let image = random_bytes(&mut rng, (DEPTH_IMAGE - COLOR_IMAGE) as usize);
            rdram[COLOR_IMAGE as usize..DEPTH_IMAGE as usize].copy_from_slice(&image);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                submit(&mut backend, &mut rdram, &words)
            }));
            let unchanged = image == rdram[COLOR_IMAGE as usize..DEPTH_IMAGE as usize];
            match result {
                Ok(Ok(())) => drawn += u32::from(!unchanged),
                Ok(Err(_)) => {
                    assert!(unchanged, "a rejected stream must not reach RDRAM");
                    rejected += 1;
                    // A latched target the backend cannot load refuses every
                    // later task, which would hide the rest of the corpus.
                    backend.color_image = None;
                    backend.depth_image = None;
                }
                Err(payload) => {
                    let message = payload
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| payload.downcast_ref::<&str>().copied())
                        .unwrap_or("non-text panic");
                    // One bucket per site: drop the operands from the text.
                    let site = message.replace(|c: char| c.is_ascii_digit(), "");
                    *panics.entry(site).or_default() += 1;
                    backend = self::backend();
                }
            }
        }
    }
    assert!(
        panics.is_empty(),
        "{} of {STREAMS} streams panicked the host: {panics:#?}",
        panics.values().sum::<u32>()
    );
    // The corpus must reach the rasterizer and the refusals, not bounce off
    // the first command.
    assert!(drawn > STREAMS / 8, "only {drawn} streams changed the image");
    assert!(rejected > STREAMS / 8, "only {rejected} streams were refused");
}

/// An 8x8 right triangle at the origin, without attribute blocks.
const TRIANGLE: [u32; 8] = [0x0880_0020, 0x0020_0000, 0x0008_0000, 0, 0, 0, 0x0008_0000, 0];
/// The same triangle with every edge on Y zero, so it covers no sample.
const EMPTY_TRIANGLE: [u32; 8] = [0x0880_0000, 0, 0x0008_0000, 0, 0, 0, 0x0008_0000, 0];

fn run(words: &[u32]) -> (Result<(), RenderError>, bool) {
    let mut rdram = vec![0x5a; RDRAM_BYTES];
    let before = rdram[COLOR_IMAGE as usize..DEPTH_IMAGE as usize].to_vec();
    let result = submit(&mut backend(), &mut rdram, words);
    (result, before != rdram[COLOR_IMAGE as usize..DEPTH_IMAGE as usize])
}

#[track_caller]
fn assert_refused(words: &[u32], expected: &str) {
    let (result, drew) = run(words);
    let error = result.expect_err("an invalid stream was accepted").to_string();
    assert!(error.contains(expected), "{error}");
    assert!(!drew, "a rejected stream must not reach RDRAM");
}

fn textured_triangle(other_modes: [u32; 2], load: bool) -> Vec<u32> {
    let mut words = Vec::new();
    words.extend(COLOR);
    words.extend(other_modes);
    words.extend(TEXEL0);
    words.extend([0xfd10_0007, TEXTURE, 0xf510_0400, 0]);
    // G_LOADTILE of 8x8 texels, or of row zero alone.
    words.extend([0xf400_0000, if load { 28 << 12 | 28 } else { 28 << 12 }]);
    words.extend([0xf200_0000, 28 << 12 | 28]);
    words.push(0x0a00_0000 | TRIANGLE[0]);
    words.extend(&TRIANGLE[1..]);
    // One texel per pixel: S advances along X and T along Y.
    words.extend([0, 0, 0x0020_0000, 0, 0, 0, 0, 0]);
    words.extend([0x0000_0020, 0, 0x0000_0020, 0, 0, 0, 0, 0]);
    words.extend(FULL_SYNC);
    words
}

#[test]
fn reserved_alpha_compare_is_refused_once_a_fragment_needs_it() {
    let stream = |triangle: [u32; 8]| [&COLOR[..], &[ONE_CYCLE, 2], &triangle, &FULL_SYNC].concat();
    assert_refused(
        &stream(TRIANGLE),
        "raw RDP triangle selected reserved G_AC alpha-compare mode 2",
    );
    let (empty, drew) = run(&stream(EMPTY_TRIANGLE));
    empty.unwrap();
    assert!(!drew);
}

#[test]
fn leaving_an_undrawn_unsupported_color_image_is_not_an_error() {
    // RGBA 4-bit: latched, never drawn through, then replaced.
    let unsupported = [0xff00_000f, COLOR_IMAGE];
    let fill = [0xef30_0000, 0, 0xf700_0000, 0xffff_ffff, 0xf601_c01c, 0];
    let (replaced, drew) = run(&[&unsupported[..], &COLOR, &fill, &FULL_SYNC].concat());
    replaced.unwrap();
    assert!(drew);
    assert_refused(
        &[&COLOR[..], &unsupported, &fill, &FULL_SYNC].concat(),
        "draws through a G_SETCIMG format=0 size=0 target",
    );
}

#[test]
fn copy_and_fill_cycle_triangles_are_refused_before_the_combiner() {
    for (cycle, name) in [(2, "Copy"), (3, "Fill")] {
        let stream = |triangle: [u32; 8]| {
            [&COLOR[..], &[0xef00_0cf0 | cycle << 20, 0], &triangle, &FULL_SYNC].concat()
        };
        assert_refused(
            &stream(TRIANGLE),
            &format!("raw RDP triangle reached the color combiner in {name} cycle"),
        );
        run(&stream(EMPTY_TRIANGLE)).0.unwrap();
    }
}

#[test]
fn uninitialized_tmem_is_refused_by_address() {
    let (loaded, drew) = run(&textured_triangle([ONE_CYCLE, 0], true));
    loaded.unwrap();
    assert!(drew);
    assert_refused(
        &textured_triangle([ONE_CYCLE, 0], false),
        "reads uninitialized TMEM bits at byte",
    );
}

#[test]
fn reserved_sampler_modes_are_refused() {
    for (modes, expected) in [
        (0xef00_02f0, "reserved RDP texture-convert mode 1"),
        (0xef00_1cf0, "reserved RDP texture-filter mode"),
        (0xef07_0cf0, "reserved RDP texture-detail mode"),
    ] {
        assert_refused(&textured_triangle([modes, 0], true), expected);
    }
}

#[test]
fn fill_rectangle_keeps_primitive_depth_across_a_width_change() {
    // The width change replaces the framebuffer that latched primitive Z.
    let (result, drew) = run(&[
        0xfe00_0000, DEPTH_IMAGE, 0xee00_0000, 0, 0xff10_0007, COLOR_IMAGE,
        // Primitive color, primitive Z, compare and update.
        ONE_CYCLE, 0x34, 0xfcff_ffff, 0xfffd_f6fb, 0xfa00_0000, 0xff00_00ff,
        0xf601_0010, 0, 0xe900_0000, 0,
    ]);
    result.unwrap();
    assert!(drew);
}

#[test]
fn images_above_physical_rdram_do_not_reach_hidden_bits() {
    const LIMIT: u32 = fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32;
    let fill = [0xef30_0000, 0, 0xf700_0000, 0xffff_ffff, 0xf601_c01c, 0];
    // A staged command image extends past RDRAM.
    let mut rdram = vec![0; LIMIT as usize + 0x1000];
    let tail = LIMIT as usize - 16;
    // The fill covers eight of sixteen pixels per row, so 8-bit rows fill
    // half of the resident tail.
    for (name, descriptor, filled) in
        [("RGBA16", 0x02, 16), ("RGBA32", 0x03, 16), ("I8", 0x11, 8), ("CI8", 0x09, 8)]
    {
        rdram[tail..].fill(0);
        for address in [LIMIT, LIMIT - 16] {
            let image = [0xff00_000f | descriptor << 19, address];
            let words = [&image[..], &fill, &FULL_SYNC].concat();
            submit(&mut backend(), &mut rdram, &words).unwrap();
            assert!(rdram[LIMIT as usize..].iter().all(|byte| *byte == 0), "{name} {address:#x}");
        }
        assert!(rdram[tail..tail + filled].iter().all(|byte| *byte == 0xff), "{name}");
    }
    let words = [&[0xfe00_0000, LIMIT][..], &FULL_SYNC].concat();
    let error = submit(&mut backend(), &mut rdram, &words).unwrap_err();
    assert!(error.to_string().contains("has no resident halfword"), "{error}");
}
