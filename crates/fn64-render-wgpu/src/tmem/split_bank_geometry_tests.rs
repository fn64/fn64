//! 32-bit (split-bank) TMEM transfer geometry, checked byte for byte against
//! a transliteration of paraLLEl-RDP's per-slot gather.
//!
//! The production path is a SCATTER: every source word is projected through
//! `project_tmem_transfer_word` and its bytes are placed the way
//! `production/execute.rs::map_physical_lanes` places split-bank lanes.
//! paraLLEl-RDP (`shaders/tmem_update.comp`, pinned 388d70f) solves the same
//! load as a GATHER: each 16-bit TMEM slot works out which texel, if any,
//! lands on it. The two formulations share no code, so agreement over every
//! slot of both halves is evidence about the geometry, not a restatement of
//! it.
//!
//! The same pairing covers the mirrored layout a 32-bit image takes through
//! a 16-bit load tile, against `update_tmem_16`'s gather.

use fn64_render_ir::TmemRange;

use super::types::{project_tmem_transfer_word, TmemTransferWordCount, TmemTransferWordIndex};
use super::{
    TileAddressMode, TileCoordinate, TileDescriptor, TileSize, TmemDxt, TmemLoadKind,
    TmemTransferLayout, TmemTransferPhysicalWord, TmemWordAddress,
};
use crate::{ImageFormat, PixelSize};

const TMEM_BYTES: usize = 4096;
const HALF_BYTES: usize = 2048;
const SLOTS_PER_HALF: i32 = 0x400;

fn rgba32_tile(line_words: u16, tmem: u16) -> TileDescriptor {
    rgba_tile(PixelSize::Bits32, line_words, tmem)
}

fn rgba_tile(size: PixelSize, line_words: u16, tmem: u16) -> TileDescriptor {
    let wrap = TileAddressMode::from_mirror_clamp(false, false);
    TileDescriptor::from_neutral_parts(
        ImageFormat::Rgba,
        size,
        line_words,
        TmemWordAddress::try_new(tmem).unwrap(),
        0,
        wrap,
        0,
        0,
        wrap,
        0,
        0,
    )
}

fn coordinate(raw: u16) -> TileCoordinate {
    TileCoordinate::try_new(raw).unwrap()
}

fn block(texels: u16, dxt: u16) -> TmemLoadKind {
    TmemLoadKind::Block {
        source_s: coordinate(0),
        source_t: coordinate(0),
        high_s: coordinate(texels - 1),
        dxt: TmemDxt::try_new(dxt).unwrap(),
    }
}

fn tile(width: u16, height: u16) -> TmemLoadKind {
    TmemLoadKind::Tile {
        bounds: TileSize::from_coordinates(
            coordinate(0),
            coordinate(0),
            coordinate((width - 1) << 2),
            coordinate((height - 1) << 2),
        ),
    }
}

/// A distinct, nonzero RGBA value for every texel of a row-major image.
fn source_texels(count: usize) -> Vec<u8> {
    (0..count)
        .flat_map(|index| {
            let index = index as u32;
            (0x0101_0101_u32
                .wrapping_add(index.wrapping_mul(0x0407_0b0d))
                .wrapping_add(index << 24))
            .to_be_bytes()
        })
        .collect()
}

fn split(physical: TmemTransferPhysicalWord) -> (TmemRange, TmemRange) {
    match physical {
        TmemTransferPhysicalWord::SplitBanks { low, high } => {
            assert_eq!((low.len(), high.len()), (4, 4));
            assert_eq!(high.start(), low.start() + HALF_BYTES as u32);
            (low, high)
        }
        TmemTransferPhysicalWord::Linear(range) => {
            panic!("a 32-bit load projected a linear fragment {range:?}")
        }
    }
}

/// fn64's scatter. `source_offset` names the byte offset of transfer word
/// `w`'s eight source bytes; a texel's high 16 bits (R,G) go to the low half
/// and its low 16 bits (B,A) to the high half, as `map_physical_lanes`'
/// `[0, 1, 4, 5, 2, 3, 6, 7]` lane table does.
fn fn64_scatter(
    descriptor: TileDescriptor,
    kind: TmemLoadKind,
    transfer_words: u16,
    words_per_row: u16,
    source: &[u8],
    source_offset: impl Fn(u16) -> usize,
) -> Vec<Option<u8>> {
    let mut tmem = vec![None; TMEM_BYTES];
    for word in 0..transfer_words {
        let geometry = project_tmem_transfer_word(
            descriptor,
            PixelSize::Bits32,
            kind,
            TmemTransferLayout::SplitBanks64,
            TmemTransferWordCount::new(u32::from(transfer_words)),
            words_per_row,
            TmemTransferWordIndex::new(u32::from(word)),
        )
        .unwrap();
        let (low, high) = split(geometry.physical());
        let bytes = &source[source_offset(word)..source_offset(word) + 8];
        let (low, high) = (low.start() as usize, high.start() as usize);
        for (lane, source_lane) in [0, 1, 4, 5].into_iter().enumerate() {
            tmem[low + lane] = Some(bytes[source_lane]);
        }
        for (lane, source_lane) in [2, 3, 6, 7].into_iter().enumerate() {
            tmem[high + lane] = Some(bytes[source_lane]);
        }
    }
    tmem
}

/// The upload paraLLEl-RDP's `Renderer::load_tile_iteration` builds, reduced
/// to the fields `update_tmem_32` reads for a 32-bit image into a 32-bit tile.
enum ParallelUpload {
    /// `UPLOAD_MODE_BLOCK`, built by [`parallel_block`]. `dxt` is the wire
    /// value; the shader's `<< 5` / `>> 16` is applied below. `stride` is
    /// `tmem_stride_words` in four-byte slots (`line * 2`).
    Block {
        dxt: i32,
        width: i32,
        stride: i32,
        min_t_mod: f32,
        max_t_mod: f32,
    },
    /// `UPLOAD_MODE_TILE`; `stride` is `tmem_stride_words = line * 4`.
    Tile {
        width: i32,
        height: i32,
        stride: i32,
    },
}

/// `Renderer::load_tile_iteration`'s LoadBlock setup (`rdp_renderer.cpp`
/// lines 3285-3399) for a 32-bit image into a 32-bit tile of `line_words`.
/// A block whose last word stays on T 0 becomes a one-row, stride-0 tile.
fn parallel_block(texels: i32, dxt: i32, line_words: i32) -> ParallelUpload {
    let pixel_count = texels & 0xfff;
    let max_t = (((pixel_count - 1) >> 1) * dxt) >> 11;
    let width = (pixel_count + 1) & !1;
    if max_t == 0 {
        return ParallelUpload::Tile {
            width,
            height: 1,
            stride: 0,
        };
    }
    let max_num = ((1 << 11) + dxt - 1) / dxt;
    let mut min_num = (1 << 11) / dxt;
    if max_num != min_num && (dxt * max_num - (1 << 11)) * max_t < dxt {
        min_num = max_num;
    }
    // `meta.stride >> 1`, doubled for 32bpp; `>> 2` gives 64bpp words.
    let stride = ((line_words << 3) >> 1) << 1;
    ParallelUpload::Block {
        dxt,
        width,
        stride: stride >> 2,
        min_t_mod: 1.0 / (max_num + (stride >> 2)) as f32,
        max_t_mod: 1.0 / (min_num + (stride >> 2)) as f32,
    }
}

/// `compute_upload_t` (`tmem_update.comp` line 102), in `f32` as the shader.
fn compute_upload_t(offset: i32, inv_stride: f32) -> i32 {
    ((offset as f32 + 0.5) * inv_stride) as i32
}

/// `update_tmem_32` (`tmem_update.comp` lines 108-317) for `vram_size == 3`
/// and no YUV: the `(row, column)` texel whose 16-bit half lands on logical
/// 16-bit slot `slot` of a half, or `None` if no iteration writes it.
///
/// `slot` is the big-endian slot at TMEM bytes `[2 * slot, 2 * slot + 1]`
/// within the half. The shader's `main` takes `gl_GlobalInvocationID.x ^ 1`
/// because its storage is host-endian `u16`s; its RDRAM reads use the same
/// `^ 1` (`vram16.data[(rdram_addr >> 1) ^ 1]`), so the logical index here
/// is the swizzle removed, not a second convention.
fn parallel_slot_texel(upload: &ParallelUpload, tmem_offset: i32, slot: i32) -> Option<(i32, i32)> {
    let tmem16_offset = (tmem_offset & 0x7ff) >> 1;
    let pixel_offset = (slot - tmem16_offset) & 0x3ff;
    let (width, stride, mut upload_x, mut upload_y, upload_x_xor) = match *upload {
        ParallelUpload::Block {
            dxt,
            width,
            stride,
            min_t_mod,
            max_t_mod,
        } if stride != 0 => {
            // Lines 148-190: try every T whose row could reach this slot,
            // highest first, the odd word of the pair before the even one.
            let dxt = dxt << 5;
            let word_offset = pixel_offset >> 1;
            let mut min_t = compute_upload_t(word_offset & !1, min_t_mod);
            let mut max_t = compute_upload_t(word_offset | 1, max_t_mod);
            let max_word_candidate = (word_offset | 1) - stride * min_t;
            let min_word_candidate = (word_offset & !1) - stride * max_t;
            min_t = min_t.max((min_word_candidate * dxt) >> 16);
            max_t = max_t.min((max_word_candidate * dxt) >> 16);
            let solution = (min_t..=max_t).rev().find_map(|t| {
                let first = (word_offset & !1) - stride * t;
                let second = (word_offset | 1) - stride * t;
                let first_t = (first * dxt) >> 16;
                let second_t = (second * dxt) >> 16;
                if ((second + second_t * stride) ^ (second_t & 1)) == word_offset {
                    Some(second)
                } else if ((first + first_t * stride) ^ (first_t & 1)) == word_offset {
                    Some(first)
                } else {
                    None
                }
            })?;
            (width, stride, (solution << 1) + (pixel_offset & 1), 0, 0)
        }
        ParallelUpload::Block { dxt, width, .. } => {
            let dxt = dxt << 5;
            let word_offset = pixel_offset >> 1;
            let first = word_offset & !1;
            let second = first + 1;
            let first_t = (first * dxt) >> 16;
            let second_t = (second * dxt) >> 16;
            let xor = if first_t != second_t {
                if (second ^ (second_t & 1)) == word_offset {
                    (second_t & 1) << 1
                } else if (first ^ (first_t & 1)) == word_offset {
                    (first_t & 1) << 1
                } else {
                    return None;
                }
            } else {
                (first_t & 1) << 1
            };
            (width, 0, pixel_offset, 0, xor)
        }
        ParallelUpload::Tile {
            width,
            height,
            stride,
        } => {
            let (mut x, mut y) = if stride == 0 {
                (pixel_offset, height - 1)
            } else {
                let y = pixel_offset / stride;
                (pixel_offset - y * stride, y)
            };
            if stride != 0 && y >= height {
                x += stride * (y - height + 1);
                y = height - 1;
            }
            (width, stride, x, y, 0)
        }
    };
    let last_line_upload_x = upload_x ^ ((upload_y & 1) << 1);
    if last_line_upload_x >= width && upload_y > 0 {
        upload_y -= 1;
        upload_x += stride;
    }
    upload_x ^= ((upload_y & 1) << 1) | upload_x_xor;
    (upload_x < width).then_some((upload_y, upload_x))
}

/// paraLLEl's gather over every slot of both halves. `texel_offset` maps a
/// `(row, column)` texel to its byte offset in `source`.
fn parallel_gather(
    upload: &ParallelUpload,
    tmem_word: u16,
    source: &[u8],
    texel_offset: impl Fn(i32, i32) -> usize,
) -> Vec<Option<u8>> {
    let mut tmem = vec![None; TMEM_BYTES];
    for slot in 0..SLOTS_PER_HALF {
        let Some((row, column)) = parallel_slot_texel(upload, i32::from(tmem_word) * 8, slot)
        else {
            continue;
        };
        let texel = &source[texel_offset(row, column)..texel_offset(row, column) + 4];
        let address = slot as usize * 2;
        // `word >>= 16 - 16 * upper_tmem`: R,G to the low half, B,A high.
        tmem[address] = Some(texel[0]);
        tmem[address + 1] = Some(texel[1]);
        tmem[HALF_BYTES + address] = Some(texel[2]);
        tmem[HALF_BYTES + address + 1] = Some(texel[3]);
    }
    tmem
}

fn assert_same_image(fn64: &[Option<u8>], parallel: &[Option<u8>]) {
    for address in 0..TMEM_BYTES {
        assert_eq!(
            fn64[address], parallel[address],
            "TMEM byte {address:#05x}: fn64 scatter vs paraLLEl-RDP gather"
        );
    }
}

/// The corpus shape: a 32x32 RGBA32 texture block-loaded to TMEM word 0 with
/// the libultra DXT for a 16-word row and a `line == 0` load tile.
fn rgba32_32x32_block(dxt: u16) -> (Vec<Option<u8>>, Vec<Option<u8>>) {
    const TEXELS: u16 = 32 * 32;
    let source = source_texels(usize::from(TEXELS));
    let words = TEXELS / 2;
    let fn64 = fn64_scatter(
        rgba32_tile(0, 0),
        block(TEXELS, dxt),
        words,
        words,
        &source,
        |w| usize::from(w) * 8,
    );
    let parallel = parallel_gather(
        &parallel_block(i32::from(TEXELS), i32::from(dxt), 0),
        0,
        &source,
        |row, column| ((row * i32::from(TEXELS) + column) * 4) as usize,
    );
    (fn64, parallel)
}

#[test]
fn rgba32_32x32_block_with_row_dxt_fills_both_halves_like_parallel_rdp() {
    let (fn64, parallel) = rgba32_32x32_block(0x80);
    assert_same_image(&fn64, &parallel);
    assert!(
        fn64.iter().all(Option::is_some),
        "a 4 KiB RGBA32 block must define every byte of both halves"
    );
}

#[test]
fn rgba32_32x32_block_with_zero_dxt_fills_both_halves_like_parallel_rdp() {
    let (fn64, parallel) = rgba32_32x32_block(0);
    assert_same_image(&fn64, &parallel);
    assert!(fn64.iter().all(Option::is_some));
}

/// The geometry itself, pinned at the words the corpus trace logged. Before
/// this fix the projection advanced one 8-byte TMEM word per source word, so
/// these read low `0..4`, `8..12` and `132..136` (word 16 being row 1,
/// exchanged) and left bytes `[8i + 4, 8i + 8)` of every word unwritten.
#[test]
fn rgba32_block_source_words_pack_four_bytes_per_half() {
    let descriptor = rgba32_tile(0, 0);
    let kind = block(32 * 32, 0x80);
    let physical = |word| {
        split(
            project_tmem_transfer_word(
                descriptor,
                PixelSize::Bits32,
                kind,
                TmemTransferLayout::SplitBanks64,
                TmemTransferWordCount::new(512),
                512,
                TmemTransferWordIndex::new(word),
            )
            .unwrap()
            .physical(),
        )
    };
    let range = |start| TmemRange::try_new(start, start + 4).unwrap();
    assert_eq!(physical(0), (range(0), range(2048)));
    assert_eq!(physical(1), (range(4), range(2052)));
    // Row 1 (16 words of 2 texels at DXT 0x80) exchanges slot pairs: word
    // 16 is slot 17, word 17 is slot 16.
    assert_eq!(physical(16), (range(68), range(2116)));
    assert_eq!(physical(17), (range(64), range(2112)));
    assert_eq!(physical(32), (range(128), range(2176)));
    assert_eq!(physical(511), (range(2040), range(4088)));
}

/// An uneven DXT: 2048 / 0x2ab is just under 3, so a row is three source
/// words and every row boundary splits a slot pair. paraLLEl resolves the
/// split pair as last-writer-wins and leaves its other slot unwritten; the
/// scatter must reproduce both the collisions and the holes.
#[test]
fn rgba32_block_with_uneven_dxt_collides_and_skips_like_parallel_rdp() {
    const TEXELS: u16 = 48;
    const DXT: u16 = 0x2ab;
    const TMEM_WORD: u16 = 3;
    let source = source_texels(usize::from(TEXELS));
    let words = TEXELS / 2;
    let fn64 = fn64_scatter(
        rgba32_tile(0, TMEM_WORD),
        block(TEXELS, DXT),
        words,
        words,
        &source,
        |w| usize::from(w) * 8,
    );
    let parallel = parallel_gather(
        &parallel_block(i32::from(TEXELS), i32::from(DXT), 0),
        TMEM_WORD,
        &source,
        |row, column| ((row * i32::from(TEXELS) + column) * 4) as usize,
    );
    assert_same_image(&fn64, &parallel);
    let footprint = &fn64[usize::from(TMEM_WORD) * 8..usize::from(TMEM_WORD) * 8 + 96];
    assert!(
        footprint.iter().any(Option::is_none),
        "positive control: this DXT must leave paraLLEl holes, or the case is not uneven"
    );
}

/// LoadTile strides rows by `line * 8` bytes per half and exchanges slot
/// pairs on odd rows. `line_words` 2 leaves a gap after each 3-word row;
/// `line_words` 1 makes consecutive rows overlap, which paraLLEl's
/// `last_line_upload_x` fallback resolves in favour of the later row.
#[test]
fn rgba32_load_tile_strides_rows_like_parallel_rdp() {
    const IMAGE_WIDTH: i32 = 5;
    const HEIGHT: u16 = 5;
    const TMEM_WORD: u16 = 5;
    // The 5-texel row reads three whole source words; the sixth texel is
    // the next image row's first, exactly as paraLLEl's `4 * upload_x`.
    let source = source_texels((IMAGE_WIDTH as usize) * usize::from(HEIGHT) + 1);
    let words_per_row = 3;
    for line_words in [2_u16, 1] {
        let fn64 = fn64_scatter(
            rgba32_tile(line_words, TMEM_WORD),
            tile(IMAGE_WIDTH as u16, HEIGHT),
            words_per_row * HEIGHT,
            words_per_row,
            &source,
            |w| {
                let (row, within) = (w / words_per_row, w % words_per_row);
                usize::from(row) * IMAGE_WIDTH as usize * 4 + usize::from(within) * 8
            },
        );
        let parallel = parallel_gather(
            &ParallelUpload::Tile {
                width: (IMAGE_WIDTH + 1) & !1,
                height: i32::from(HEIGHT),
                stride: i32::from(line_words) * 4,
            },
            TMEM_WORD,
            &source,
            |row, column| ((row * IMAGE_WIDTH + column) * 4) as usize,
        );
        assert_same_image(&fn64, &parallel);
        // Two bytes per texel per half: row 0's six texels are 12 bytes.
        let base = usize::from(TMEM_WORD) * 8;
        for half in [base, base + HALF_BYTES] {
            assert!(
                fn64[half..half + 12].iter().all(Option::is_some),
                "line {line_words}: row 0's six texels must be defined in both halves"
            );
        }
    }
}

/// fn64's split-bank scatter and paraLLEl's gather for a `texels`-texel
/// RGBA32 block into a 32-bit tile of `line_words` at `tmem_word`.
fn rgba32_block_images(
    texels: u16,
    dxt: u16,
    line_words: u16,
    tmem_word: u16,
) -> (Vec<Option<u8>>, Vec<Option<u8>>, ParallelUpload) {
    let source = source_texels(usize::from(texels) + 1);
    let words = texels.div_ceil(2);
    let fn64 = fn64_scatter(
        rgba32_tile(line_words, tmem_word),
        block(texels, dxt),
        words,
        words,
        &source,
        |w| usize::from(w) * 8,
    );
    let upload = parallel_block(i32::from(texels), i32::from(dxt), i32::from(line_words));
    let parallel = parallel_gather(&upload, tmem_word, &source, |_, column| {
        (column * 4) as usize
    });
    (fn64, parallel, upload)
}

/// A block from TMEM word 255 runs off the end of each half: slots 510 and
/// 511 take words 0 and 1, slot 0 wraps to take word 2 (`& 0x1ff` in
/// `SplitBankSlot`; paraLLEl's `pixel_offset & 0x3ff`). At DXT `0x400` the
/// wrapped words are also row 1, so the exchange crosses the wrap.
#[test]
fn rgba32_block_wraps_from_slot_511_to_slot_0_like_parallel_rdp() {
    for dxt in [0, 0x400] {
        let (fn64, parallel, _) = rgba32_block_images(8, dxt, 0, 255);
        assert_same_image(&fn64, &parallel);
        for half in [0, HALF_BYTES] {
            assert!(
                fn64[half..half + 8]
                    .iter()
                    .chain(&fn64[half + 2040..half + 2048])
                    .all(Option::is_some),
                "DXT {dxt:#x}: both ends of each half must be written"
            );
        }
    }
}

/// A LoadBlock through a tile with `line != 0` adds `line` TMEM words per T
/// row on top of the DXT advance: `update_tmem_32`'s `stride != 0` search
/// (lines 148-190), the only paraLLEl path that solves for T. The uneven
/// DXT `0x2ab` also takes `load_tile_iteration`'s uneven-step bounds.
#[test]
fn rgba32_block_with_a_line_stride_matches_parallel_rdp_t_search() {
    for (texels, dxt, line_words, tmem_word) in [
        (64, 0x200, 1, 2),
        (64, 0x200, 3, 0),
        (96, 0x80, 2, 7),
        (48, 0x2ab, 1, 3),
    ] {
        let (fn64, parallel, upload) = rgba32_block_images(texels, dxt, line_words, tmem_word);
        assert!(
            matches!(upload, ParallelUpload::Block { stride, .. } if stride != 0),
            "positive control: {texels} texels at DXT {dxt:#x} must take the stride search"
        );
        assert_same_image(&fn64, &parallel);
        assert!(
            fn64.iter().filter(|byte| byte.is_some()).count() >= usize::from(texels) * 4 - 8,
            "{texels} texels at DXT {dxt:#x}, line {line_words}: the load must land"
        );
    }
}

/// fn64's scatter for `TmemTransferLayout::MirroredLinear64`: each source
/// word whole into its linear destination, lanes `^ 4` on odd rows, later
/// words overwriting earlier ones (`map_physical_lanes`' linear arm).
fn fn64_mirrored_scatter(
    descriptor: TileDescriptor,
    kind: TmemLoadKind,
    transfer_words: u16,
    words_per_row: u16,
    source: &[u8],
    source_offset: impl Fn(u16) -> usize,
) -> Vec<Option<u8>> {
    let mut tmem = vec![None; TMEM_BYTES];
    for word in 0..transfer_words {
        let geometry = project_tmem_transfer_word(
            descriptor,
            PixelSize::Bits32,
            kind,
            TmemTransferLayout::MirroredLinear64,
            TmemTransferWordCount::new(u32::from(transfer_words)),
            words_per_row,
            TmemTransferWordIndex::new(u32::from(word)),
        )
        .unwrap();
        let TmemTransferPhysicalWord::Linear(range) = geometry.physical() else {
            panic!("a mirrored load projected a split-bank fragment");
        };
        assert_eq!(range.len(), 8);
        let exchange = usize::from(geometry.odd_row_exchange()) * 4;
        for lane in 0..8 {
            tmem[range.start() as usize + (lane ^ exchange)] =
                Some(source[source_offset(word) + lane]);
        }
    }
    tmem
}

/// `update_tmem_16` (`tmem_update.comp` lines 319-450) for `vram_size == 3`,
/// `tmem_size == 2`, in tile mode -- the mode `load_tile_iteration` gives
/// every such load it accepts (a LoadBlock only with T 0 throughout, as one
/// stride-0 row). `width` is the image texel span, `stride` the tile's
/// `line * 4` 16-bit units, `tex_width` the image row in texels.
fn parallel_mirrored_gather(
    width: i32,
    height: i32,
    stride: i32,
    tex_width: i32,
    tmem_word: u16,
    source: &[u8],
) -> Vec<Option<u8>> {
    let vram_effective_width = (width + 1) & !1;
    let tmem_width = (width + 3) & !3;
    let tmem16_offset = ((i32::from(tmem_word) * 8) & 0xfff) >> 1;
    let mut tmem = vec![None; TMEM_BYTES];
    for tmem16_index in 0..(TMEM_BYTES as i32 / 2) {
        let pixel_offset = (tmem16_index - tmem16_offset) & 0x7ff;
        let (mut upload_x, upload_y) = if stride == 0 {
            (pixel_offset, height - 1)
        } else {
            let y = compute_upload_t(pixel_offset, 1.0 / stride as f32);
            let x = pixel_offset - y * stride;
            if y >= height {
                (x + stride * (y - height + 1), height - 1)
            } else {
                (x, y)
            }
        };
        // "If TMEM is N bpp but VRAM is 2N bpp, we will get mirrored writes
        // here. Select which half of the 2N bpp load we observe in TMEM."
        let mut iteration_offset = (upload_x & !3) * 4;
        if (upload_x & !3) + 2 < vram_effective_width {
            iteration_offset += 8;
        }
        if upload_x >= tmem_width {
            continue;
        }
        upload_x ^= (upload_y & 1) << 1;
        let address = (upload_y * tex_width * 4 + iteration_offset + 2 * (upload_x & 3)) as usize;
        tmem[tmem16_index as usize * 2] = Some(source[address]);
        tmem[tmem16_index as usize * 2 + 1] = Some(source[address + 1]);
    }
    tmem
}

/// A 32-bit image through a 16-bit LoadTile: odd and even image widths, a
/// row stride with a gap (`line` 2) and one that overlaps (`line` 1).
#[test]
fn rgba32_image_through_sixteen_bit_load_tile_mirrors_like_parallel_rdp() {
    const HEIGHT: u16 = 3;
    const TMEM_WORD: u16 = 3;
    for image_width in [5_u16, 6, 8] {
        let words_per_row = image_width.div_ceil(2);
        let source = source_texels(usize::from(image_width * HEIGHT) + 1);
        for line_words in [2_u16, 1] {
            let fn64 = fn64_mirrored_scatter(
                rgba_tile(PixelSize::Bits16, line_words, TMEM_WORD),
                tile(image_width, HEIGHT),
                words_per_row * HEIGHT,
                words_per_row,
                &source,
                |w| {
                    let (row, within) = (w / words_per_row, w % words_per_row);
                    usize::from(row * image_width) * 4 + usize::from(within) * 8
                },
            );
            let parallel = parallel_mirrored_gather(
                i32::from(image_width),
                i32::from(HEIGHT),
                i32::from(line_words) * 4,
                i32::from(image_width),
                TMEM_WORD,
                &source,
            );
            assert_same_image(&fn64, &parallel);
            let base = usize::from(TMEM_WORD) * 8;
            assert!(
                fn64[base..base + 8].iter().all(Option::is_some),
                "width {image_width}, line {line_words}: row 0 must land"
            );
        }
    }
}

/// The LoadBlock `load_tile_iteration` accepts for this pairing: every word
/// on T 0, one stride-0 row.
#[test]
fn rgba32_block_through_sixteen_bit_tile_mirrors_like_parallel_rdp() {
    const TMEM_WORD: u16 = 5;
    for (texels, dxt) in [(7_u16, 0_u16), (8, 0x100), (16, 0)] {
        let words = texels.div_ceil(2);
        let source = source_texels(usize::from(texels) + 1);
        let fn64 = fn64_mirrored_scatter(
            rgba_tile(PixelSize::Bits16, 0, TMEM_WORD),
            block(texels, dxt),
            words,
            words,
            &source,
            |w| usize::from(w) * 8,
        );
        let parallel = parallel_mirrored_gather(i32::from(texels), 1, 0, 0, TMEM_WORD, &source);
        assert_same_image(&fn64, &parallel);
    }
}

/// Split-bank loads with `tmem >= 256` (high-half word base) alias modulo 256
/// words into each 2 KiB half, matching paraLLEl-RDP `update_tmem_32`'s
/// `(tmem_offset & 0x7ff) >> 1`.
#[test]
fn rgba32_high_half_base_block_and_tile_match_parallel_rdp() {
    // LoadBlock at tmem=384, line=0, 256 texels, dxt=256.
    const BLOCK_TEXELS: u16 = 256;
    const BLOCK_DXT: u16 = 256;
    const BLOCK_TMEM: u16 = 384;
    let block_src = source_texels(usize::from(BLOCK_TEXELS));
    let block_words = BLOCK_TEXELS / 2;
    let fn64_b = fn64_scatter(
        rgba32_tile(0, BLOCK_TMEM),
        block(BLOCK_TEXELS, BLOCK_DXT),
        block_words,
        block_words,
        &block_src,
        |w| usize::from(w) * 8,
    );
    let parallel_b = parallel_gather(
        &parallel_block(i32::from(BLOCK_TEXELS), i32::from(BLOCK_DXT), 0),
        BLOCK_TMEM,
        &block_src,
        |row, col| ((row * i32::from(BLOCK_TEXELS) + col) * 4) as usize,
    );
    assert_same_image(&fn64_b, &parallel_b);
    let fn64_b_aliased = fn64_scatter(
        rgba32_tile(0, BLOCK_TMEM & 0xff),
        block(BLOCK_TEXELS, BLOCK_DXT),
        block_words,
        block_words,
        &block_src,
        |w| usize::from(w) * 8,
    );
    assert_same_image(&fn64_b, &fn64_b_aliased);

    // LoadTile at tmem=256, line=4, 16x16 texels.
    const TILE_W: u16 = 16;
    const TILE_H: u16 = 16;
    const TILE_LINE: u16 = 4;
    const TILE_TMEM: u16 = 256;
    let tile_src = source_texels(usize::from(TILE_W * TILE_H));
    let words_per_row = TILE_W / 2;
    let fn64_t = fn64_scatter(
        rgba32_tile(TILE_LINE, TILE_TMEM),
        tile(TILE_W, TILE_H),
        words_per_row * TILE_H,
        words_per_row,
        &tile_src,
        |w| usize::from(w) * 8,
    );
    let parallel_t = parallel_gather(
        &ParallelUpload::Tile {
            width: i32::from(TILE_W),
            height: i32::from(TILE_H),
            stride: i32::from(TILE_LINE) * 4,
        },
        TILE_TMEM,
        &tile_src,
        |row, col| ((row * i32::from(TILE_W) + col) * 4) as usize,
    );
    assert_same_image(&fn64_t, &parallel_t);
}
