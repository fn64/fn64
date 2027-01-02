// The split module trees feed names through use-super glob chains; rustc
// accepts these imports at check time yet its fix pass calls them unused,
// and removing them breaks the build (pattern-bound constants, glob-fed
// children). Suppressed until the trees are normalized to single-source
// imports; see the file-split PR notes.
#![allow(unused_imports)]

use super::entries::decode_error;
use super::types::Texture;
use super::state::*;
use fn64_render::RenderError;

// --- Texture format decode (F3DEX2-CONCEPTS.md §5.1) --------------------
//
// Format/size selector values: OoT `include/ultra64/gbi.h:331-378`.
// Texel bit layouts and channel expansion: RT64 (MIT)
// `src/shaders/Formats.hlsli:56-119` and
// `src/shaders/TextureDecoder.hlsli:30-120,149-204`.

/// RDP image formats (`G_IM_FMT_*`) as encoded in the SETTIMG/SETTILE
/// format field.
pub(super) const G_IM_FMT_RGBA: u8 = 0;
pub(super) const G_IM_FMT_YUV: u8 = 1;
pub(super) const G_IM_FMT_CI: u8 = 2;
pub(super) const G_IM_FMT_IA: u8 = 3;
pub(super) const G_IM_FMT_I: u8 = 4;

/// Pixel sizes (`G_IM_SIZ_*`): 4/8/16/32 bits-per-texel selectors.
pub(super) const G_IM_SIZ_4B: u8 = 0;
pub(super) const G_IM_SIZ_8B: u8 = 1;
pub(super) const G_IM_SIZ_16B: u8 = 2;
pub(super) const G_IM_SIZ_32B: u8 = 3;

/// Expand a 16-bit RGBA5551 texel to RGBA8888 (5/5/5/1, big-endian).
/// RT64 `Formats.hlsli:83-92` gives the exact shifts and 5-to-8 replication;
/// OoT `gbi.h:334,345` identifies this as `G_IM_FMT_RGBA/G_IM_SIZ_16b`.
#[inline]
pub(super) fn rgba5551_to_rgba8888(px: u16) -> [u8; 4] {
    let r5 = ((px >> 11) & 0x1F) as u8;
    let g5 = ((px >> 6) & 0x1F) as u8;
    let b5 = ((px >> 1) & 0x1F) as u8;
    let a1 = (px & 0x01) as u8;
    // 5-bit -> 8-bit: replicate high bits into the low bits (v<<3 | v>>2).
    let expand5 = |v: u8| (v << 3) | (v >> 2);
    [
        expand5(r5),
        expand5(g5),
        expand5(b5),
        if a1 != 0 { 255 } else { 0 },
    ]
}

/// Expand IA16 (8-bit intensity, 8-bit alpha) to RGBA8888, matching RT64
/// `Formats.hlsli:108-111` (`gbi.h:337,345`).
#[inline]
pub(super) fn ia16_to_rgba8888(hi: u8, lo: u8) -> [u8; 4] {
    [hi, hi, hi, lo]
}

/// Expand IA8 (4-bit intensity, 4-bit alpha) to RGBA8888, matching RT64
/// `Formats.hlsli:75-80` (`gbi.h:337,344`).
#[inline]
pub(super) fn ia8_to_rgba8888(byte: u8) -> [u8; 4] {
    let i4 = byte >> 4;
    let a4 = byte & 0x0F;
    let i = (i4 << 4) | i4;
    let a = (a4 << 4) | a4;
    [i, i, i, a]
}

/// Expand IA4 (3-bit intensity, 1-bit alpha) to RGBA8888, matching RT64
/// `Formats.hlsli:61-64` (`gbi.h:337,343`).
#[inline]
pub(super) fn ia4_to_rgba8888(nibble: u8) -> [u8; 4] {
    let i3 = (nibble >> 1) & 0x07;
    // Exact 3-to-8 replication: abc -> abcabcab.
    let i = (i3 << 5) | (i3 << 2) | (i3 >> 1);
    [i, i, i, if nibble & 1 != 0 { 255 } else { 0 }]
}

/// Expand I8 (8-bit intensity; alpha = intensity) to RGBA8888, matching
/// RT64 `Formats.hlsli:71-73` (`gbi.h:338,344`).
#[inline]
pub(super) fn i8_to_rgba8888(byte: u8) -> [u8; 4] {
    [byte, byte, byte, byte]
}

/// Expand I4 (4-bit intensity; alpha = intensity) to RGBA8888, matching
/// RT64 `Formats.hlsli:56-59` (`gbi.h:338,343`).
#[inline]
pub(super) fn i4_to_rgba8888(nibble: u8) -> [u8; 4] {
    let i = (nibble << 4) | nibble;
    [i, i, i, i]
}

/// Select one 4-bit texel from a packed byte. RT64
/// `TextureDecoder.hlsli:170-172` selects the high nibble for even columns
/// and the low nibble for odd columns.
#[inline]
pub(super) fn packed_nibble(byte: u8, texel_index: usize) -> u8 {
    if texel_index & 1 == 0 {
        byte >> 4
    } else {
        byte & 0x0F
    }
}

/// Inclusive integer S endpoints. With SL=0, SH is the public macro's
/// ten-bit count-minus-one. See HARDWARE-AMBIGUITY, LoadTLUT source span.
pub(super) fn load_tlut_span(w0: u32, w1: u32, width: u16) -> Result<(usize, usize), RenderError> {
    let first = ((w0 >> 14) & 0x3ff) as usize;
    let last = ((w1 >> 14) & 0x3ff) as usize;
    let count = last
        .checked_sub(first)
        .ok_or_else(|| decode_error("G_LOADTLUT reversed S span"))?
        + 1;
    let row = ((w0 >> 2) & 0x3ff) as usize * usize::from(width);
    Ok((row + first, count))
}

#[cfg(test)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum TextureLoad {
    Block,
    Tile { source_x: u32, source_y: u32 },
}

pub(super) fn source_texel(rdram: &[u8], base: usize, index: usize, size: u8) -> u32 {
    match size {
        G_IM_SIZ_4B => {
            let byte = read_u8(rdram, base + index / 2);
            u32::from(packed_nibble(byte, index))
        }
        G_IM_SIZ_8B => u32::from(read_u8(rdram, base + index)),
        G_IM_SIZ_16B => u32::from(read_u16(rdram, base + index * 2)),
        G_IM_SIZ_32B => {
            let offset = base + index * 4;
            u32::from_be_bytes([
                read_u8(rdram, offset),
                read_u8(rdram, offset + 1),
                read_u8(rdram, offset + 2),
                read_u8(rdram, offset + 3),
            ])
        }
        _ => unreachable!("RDP image size is a two-bit field"),
    }
}

pub(super) fn check_texture_source_range(
    rdram: &[u8],
    base: usize,
    last_index: usize,
    size: u8,
    command: &str,
) -> Result<(), RenderError> {
    let last_byte = match size {
        G_IM_SIZ_4B => last_index / 2,
        G_IM_SIZ_8B => last_index,
        G_IM_SIZ_16B => last_index * 2 + 1,
        G_IM_SIZ_32B => last_index * 4 + 3,
        _ => unreachable!("RDP image size is a two-bit field"),
    };
    if base
        .checked_add(last_byte)
        .is_none_or(|end| end >= rdram.len())
    {
        return Err(decode_error(format!(
            "{command} source texel {last_index} exceeds RDRAM length {:#x}",
            rdram.len()
        )));
    }
    Ok(())
}

/// One raw 12-bit `G_LOADTILE` S/T field, in quarter texels (10.2).
#[derive(Clone, Copy, Debug)]
struct QuarterTexel(u16);

impl QuarterTexel {
    fn from_field(word: u32, shift: u32) -> Self {
        Self(((word >> shift) & 0x0fff) as u16)
    }

    fn texel(self) -> TexelIndex {
        TexelIndex(usize::from(self.0 >> 2))
    }
}

/// A whole-texel coordinate: a `G_LOADTILE` field's integer part, or one
/// of `G_LOADBLOCK`'s raw 12-bit integer S/TL fields.
#[derive(Clone, Copy, Debug)]
struct TexelIndex(usize);

impl TexelIndex {
    fn from_block_field(word: u32, shift: u32) -> Self {
        Self(((word >> shift) & 0x0fff) as usize)
    }
}

/// What one `G_LOADTILE` moves: `width` texels a row for `rows` rows.
#[derive(Clone, Copy, Debug)]
struct LoadTileExtent {
    width: usize,
    rows: usize,
}

/// `G_LOADTILE`'s transferred extent, or `None` when the command moves
/// nothing and leaves the tile's size unchanged.
///
/// paraLLEl-RDP (MIT) `rdp_renderer.cpp` `Renderer::load_tile`, pinned
/// 388d70f, lines 3113-3122: integer high T below integer low T is a
/// no-op, and the width is the 12-bit wrapped
/// `((sh >> 2) - (sl >> 2) + 1) & 0xfff`, a no-op when zero. Any other
/// inverted S wraps to a real 3074..=4095-texel row read from `sl`
/// onward; TMEM writes wrap in the 4 KiB physical domain
/// (`Tmem::physical_byte`). paraLLEl-RDP's own drop of loads wider than
/// 2 KiB per line ("Pure insanity", lines 3192-3197) is an implementation
/// limit, not a hardware rule, and is not mirrored. Mirrored by
/// `fn64-render-wgpu`'s `TileSize::load_tile_extent`.
fn load_tile_extent(
    low_s: QuarterTexel,
    low_t: QuarterTexel,
    high_s: QuarterTexel,
    high_t: QuarterTexel,
) -> Option<LoadTileExtent> {
    let (low_s, low_t, high_s, high_t) = (low_s.texel(), low_t.texel(), high_s.texel(), high_t.texel());
    if high_t.0 < low_t.0 {
        return None;
    }
    let width = (high_s.0.wrapping_sub(low_s.0).wrapping_add(1)) & 0x0fff;
    (width != 0).then_some(LoadTileExtent {
        width,
        rows: high_t.0 - low_t.0 + 1,
    })
}

/// `G_LOADBLOCK`'s inclusive texel count, or `None` when the command moves
/// nothing and leaves the tile's size unchanged.
///
/// paraLLEl-RDP `Renderer::load_tile`, pinned 388d70f, lines 3123-3128:
/// `(sh - sl + 1) & 0xfff` on the raw 12-bit S fields, a no-op when zero or
/// above 2048. An inverted span is a no-op unless `sl - sh >= 2049`, where
/// it wraps to a real count read from `sl` onward. Mirrored by
/// `fn64-render-wgpu`'s `LoadBlockTexelCount::from_wire`.
fn load_block_texel_count(low_s: TexelIndex, high_s: TexelIndex) -> Option<usize> {
    let count = (high_s.0.wrapping_sub(low_s.0).wrapping_add(1)) & 0x0fff;
    (count != 0 && count <= 2048).then_some(count)
}

/// A LoadBlock's 512 destination units: 64-bit TMEM words, or four-byte
/// slots per split-bank half for a 32-bit image.
const TMEM_BLOCK_DESTINATION_UNITS: usize = 512;

/// Texels one 64-bit DMA word carries for a source image size.
///
/// The load DMA moves whole words, so a row (LoadTile) or block (LoadBlock)
/// whose logical texels stop mid-word still copies that word's remaining
/// bytes from the RDRAM after it into TMEM: paraLLEl-RDP
/// `rdp_renderer.cpp` `load_tile_iteration`, pinned 388d70f, lines
/// 3417-3425 (`vram_effective_width` rounded to 8, 4 or 2 texels for 8-,
/// 16- and 32-bit images) and 3445-3448 (16 texels for 4-bit tiles).
const fn texels_per_dma_word(size: u8) -> usize {
    16 >> size
}

/// The odd-row TMEM exchange selector for one transferred row: the row's
/// parity counted from the load's first row, with no source-T term.
/// paraLLEl-RDP `shaders/tmem_update.comp`, pinned 388d70f, lines 375-380
/// and 446: `upload_y` counts from zero for every load, and the exchange is
/// `(upload_y & 1) << 1` in 16-bit slots. Read back by `Tmem::read_texel`
/// from the tile-relative row, the same rule.
const fn odd_transfer_row(row: usize) -> bool {
    row & 1 != 0
}

fn uses_mirrored_words(image_size: u8, tile: Tile) -> bool {
    image_size == G_IM_SIZ_32B && tile.siz == G_IM_SIZ_16B && tile.fmt != G_IM_FMT_YUV
}

/// A 16-bit tile advances one TMEM word per four texels, but the 32-bit
/// source supplies only two per DMA word. Each pair writes the same eight
/// bytes in order. An unpaired final word lands in full, including padding.
/// See HARDWARE-AMBIGUITY.md, "Mirrored 32-bit texture loads".
fn load_mirrored_rows(
    rdram: &[u8],
    tex: &mut TexState,
    tile: Tile,
    base: usize,
    first_texel: usize,
    extent: LoadTileExtent,
    command: &str,
) -> Result<(), RenderError> {
    let stride = usize::from(tex.timg_width);
    let texels_per_word = texels_per_dma_word(G_IM_SIZ_32B);
    let words = extent.width.div_ceil(texels_per_word);
    let last = first_texel + (extent.rows - 1) * stride + words * texels_per_word - 1;
    check_texture_source_range(rdram, base, last, G_IM_SIZ_32B, command)?;
    let tmem = std::rc::Rc::make_mut(&mut tex.tmem);
    for row in 0..extent.rows {
        let source = base + (first_texel + row * stride) * 4;
        let destination = Tmem::row_base(tile, row);
        for word in 0..words {
            for lane in 0..8 {
                let value = read_u8(rdram, source + word * 8 + lane);
                tmem.write_byte(destination + (word / 2) * 8 + lane, odd_transfer_row(row), value);
            }
        }
    }
    Ok(())
}

fn check_yuv_load(
    tile: Tile,
    origin: usize,
    count: usize,
    command: &str,
) -> Result<(), RenderError> {
    if (tile.fmt, tile.siz) != (G_IM_FMT_YUV, G_IM_SIZ_16B) {
        return Err(decode_error(format!(
            "YUV {command} requires a YUV16 load descriptor"
        )));
    }
    if !origin.is_multiple_of(2) || !count.is_multiple_of(2) {
        return Err(decode_error(format!(
            "YUV {command} requires an even source origin and texel count"
        )));
    }
    Ok(())
}

pub(super) fn load_tile_into_tmem(
    rdram: &[u8],
    tex: &mut TexState,
    segments: &[u32; 16],
    tile_index: usize,
    w0: u32,
    w1: u32,
) -> Result<(), RenderError> {
    let low_s = QuarterTexel::from_field(w0, 12);
    let low_t = QuarterTexel::from_field(w0, 0);
    let high_s = QuarterTexel::from_field(w1, 12);
    let high_t = QuarterTexel::from_field(w1, 0);
    let Some(LoadTileExtent { width, rows }) = load_tile_extent(low_s, low_t, high_s, high_t)
    else {
        return Ok(());
    };
    let (source_x, source_y) = (low_s.texel().0, low_t.texel().0);
    if tex.timg_width == 0 {
        return Err(decode_error(
            "G_LOADTILE decoded before G_SETTIMG latched a source width",
        ));
    }
    let base = resolve_addr(segments, tex.timg_addr);
    let tile = tex.tiles[tile_index];
    if tex.timg_fmt == G_IM_FMT_YUV {
        let last_index =
            ((source_y + rows - 1) * usize::from(tex.timg_width)) + source_x + width - 1;
        check_texture_source_range(rdram, base, last_index, tex.timg_siz, "G_LOADTILE")?;
        check_yuv_load(tile, source_x, width, "G_LOADTILE")?;
        for y in 0..rows {
            let source_row = source_y + y;
            for pair in 0..width / 2 {
                let index = source_row * usize::from(tex.timg_width) + source_x + pair * 2;
                let offset = base + index * 2;
                std::rc::Rc::make_mut(&mut tex.tmem).write_yuv_pair(
                    tile,
                    pair,
                    y,
                    odd_transfer_row(y),
                    [
                        read_u8(rdram, offset),
                        read_u8(rdram, offset + 1),
                        read_u8(rdram, offset + 2),
                        read_u8(rdram, offset + 3),
                    ],
                )?;
            }
        }
    } else if uses_mirrored_words(tex.timg_siz, tile) {
        load_mirrored_rows(
            rdram,
            tex,
            tile,
            base,
            source_y * usize::from(tex.timg_width) + source_x,
            LoadTileExtent { width, rows },
            "G_LOADTILE",
        )?;
    } else {
        let transferred = width.next_multiple_of(texels_per_dma_word(tex.timg_siz));
        let last_index =
            ((source_y + rows - 1) * usize::from(tex.timg_width)) + source_x + transferred - 1;
        check_texture_source_range(rdram, base, last_index, tex.timg_siz, "G_LOADTILE")?;
        check_split_bank_load_base(tile, tex.timg_siz)?;
        for y in 0..rows {
            let source_row = source_y + y;
            for x in 0..transferred {
                let index = source_row * usize::from(tex.timg_width) + source_x + x;
                let value = source_texel(rdram, base, index, tex.timg_siz);
                // The same Table 7 usage notes allow image and load-tile
                // sizes to differ. DRAM addressing and transferred bit width
                // belong to G_SETTIMG; the tile still owns TMEM base/line.
                std::rc::Rc::make_mut(&mut tex.tmem).write_texel(
                    tile,
                    x,
                    y,
                    odd_transfer_row(y),
                    tex.timg_siz,
                    value,
                );
            }
        }
    }

    let tile = &mut tex.tiles[tile_index];
    tile.uls = low_s.0;
    tile.ult = low_t.0;
    tile.lrs = high_s.0;
    tile.lrt = high_t.0;
    Ok(())
}

/// A split-bank 32-bit load requires its descriptor to start in low
/// TMEM; rows past the half then wrap inside it (`Tmem::write_texel`), as
/// `fn64-render-wgpu`'s `SplitBankSlot::project` wraps modulo its 512
/// half-bank slots.
fn check_split_bank_load_base(tile: Tile, size: u8) -> Result<(), RenderError> {
    if size == G_IM_SIZ_32B && usize::from(tile.tmem) * 8 >= TMEM_HALF_BYTES {
        return Err(decode_error(format!(
            "32-bit texture load base word {} is outside low TMEM",
            tile.tmem
        )));
    }
    Ok(())
}

pub(super) fn load_block_into_tmem(
    rdram: &[u8],
    tex: &mut TexState,
    segments: &[u32; 16],
    tile_index: usize,
    w0: u32,
    w1: u32,
) -> Result<(), RenderError> {
    let source_s = TexelIndex::from_block_field(w0, 12);
    let source_t = TexelIndex::from_block_field(w0, 0);
    let high_s = TexelIndex::from_block_field(w1, 12);
    let dxt = (w1 & 0x0fff) as usize;
    let Some(count) = load_block_texel_count(source_s, high_s) else {
        return Ok(());
    };
    if tex.timg_width == 0 {
        return Err(decode_error(
            "G_LOADBLOCK decoded before G_SETTIMG latched a source width",
        ));
    }

    let start = source_t.0 * usize::from(tex.timg_width) + source_s.0;
    let base = resolve_addr(segments, tex.timg_addr);
    let tile = tex.tiles[tile_index];
    if tex.timg_fmt == G_IM_FMT_YUV {
        check_texture_source_range(rdram, base, start + count - 1, tex.timg_siz, "G_LOADBLOCK")?;
        check_yuv_load(tile, start, count, "G_LOADBLOCK")?;
        for offset in (0..count).step_by(2) {
            let word = offset / 8;
            let t_advance = (word * dxt) >> 11;
            let destination_word =
                usize::from(tile.tmem) + word + t_advance * usize::from(tile.line);
            let destination = Tile {
                tmem: (destination_word & 0x01ff) as u16,
                line: 0,
                ..tile
            };
            let source_offset = base + (start + offset) * 2;
            std::rc::Rc::make_mut(&mut tex.tmem).write_yuv_pair(
                destination,
                (offset % 8) / 2,
                0,
                odd_transfer_row(t_advance),
                [
                    read_u8(rdram, source_offset),
                    read_u8(rdram, source_offset + 1),
                    read_u8(rdram, source_offset + 2),
                    read_u8(rdram, source_offset + 3),
                ],
            )?;
        }
    } else if uses_mirrored_words(tex.timg_siz, tile)
        && (count.div_ceil(texels_per_dma_word(tex.timg_siz)) - 1) * dxt < 0x800
    {
        // Only a block whose last DMA word stays on T=0 is a single
        // mirrored row. Advancing T remains a lane gap (#329): wgpu
        // declines it and the reference retains its split-bank behavior.
        load_mirrored_rows(
            rdram,
            tex,
            tile,
            base,
            start,
            LoadTileExtent { width: count, rows: 1 },
            "G_LOADBLOCK",
        )?;
    } else {
        // Table 8 defines DXT stepping per transferred 64-bit word, so the
        // number of command texels per word comes from the source image size,
        // not a deliberately mismatched load descriptor.
        let texels_per_word = texels_per_dma_word(tex.timg_siz);
        let transferred = count.next_multiple_of(texels_per_word);
        check_texture_source_range(
            rdram,
            base,
            start + transferred - 1,
            tex.timg_siz,
            "G_LOADBLOCK",
        )?;
        check_split_bank_load_base(tile, tex.timg_siz)?;
        // A 32-bit word fills one slot per split-bank half, so its line
        // stride is two slots per TMEM word.
        let stride = usize::from(tile.line) * if tex.timg_siz == G_IM_SIZ_32B { 2 } else { 1 };
        for offset in 0..transferred {
            let word = offset / texels_per_word;
            let t_advance = (word * dxt) >> 11;
            // paraLLEl-RDP (pinned 388d70f) gathers each of the 512 TMEM
            // words or split-bank slots from the source word whose
            // destination, relative to the tile base, equals it
            // (`tmem_update.comp` `update_tmem_16` lines 321-373,
            // `update_tmem_32` lines 110-193). A word whose relative
            // destination reaches 512 never lands and does not wrap onto
            // earlier words. That destination only grows, so the load
            // stops at the first such word.
            let relative = word + t_advance * stride;
            if relative >= TMEM_BLOCK_DESTINATION_UNITS {
                break;
            }
            // A 32-bit source word fills ONE four-byte slot of each 2 KiB
            // half, two slots per TMEM word: paraLLEl-RDP `tmem_update.comp`
            // `update_tmem_32` (slot k of a half holds texel k) and RT64
            // `loadToTMEMCommon<RGBA32>`'s `tmemAdvance = 0x4`. Placing it
            // at a whole TMEM word, as every narrower size does, wrote only
            // the first four bytes of each low/high word.
            let (destination_word, column) = if tex.timg_siz == G_IM_SIZ_32B {
                let slot = (usize::from(tile.tmem) * 2 + relative) & 0x01ff;
                (slot / 2, (slot % 2) * 2 + offset % texels_per_word)
            } else {
                (usize::from(tile.tmem) + relative, offset % texels_per_word)
            };
            let destination = Tile {
                tmem: (destination_word & 0x01ff) as u16,
                line: 0,
                ..tile
            };
            let value = source_texel(rdram, base, start + offset, tex.timg_siz);
            std::rc::Rc::make_mut(&mut tex.tmem).write_texel(
                destination,
                column,
                0,
                odd_transfer_row(t_advance),
                tex.timg_siz,
                value,
            );
        }
    }

    let tile = &mut tex.tiles[tile_index];
    tile.uls = source_s.0 as u16;
    tile.ult = source_t.0 as u16;
    tile.lrs = high_s.0 as u16;
    tile.lrt = (dxt as u16) & 0x0fff;
    Ok(())
}

#[cfg(test)]
pub(super) fn palette_color(tlut: &[[u8; 4]], index: usize, format: &str) -> [u8; 4] {
    *tlut.get(index).unwrap_or_else(|| {
        panic!(
            "{format} texel index {index} exceeds the loaded {}-entry TLUT",
            tlut.len()
        )
    })
}

/// Test-only direct decoder retained as a format-conversion oracle. Production
/// display-list execution loads and samples physical [`Tmem`] instead.
/// Decode the texture bound to `tile` from the latched `G_SETTIMG` image out
/// of RDRAM into an RGBA8888 [`Texture`], sized by the tile's
/// `G_SETTILESIZE` extent. Unsupported dimensions or formats trap by their
/// decoded fields; a texture request must never degrade into flat shading.
/// Covers the common OoT formats: RGBA16/32, RGBA4/8 hardware
/// aliases, IA16/IA8/IA4, I8/I4, and CI8/CI4 (via the loaded TLUT).
///
/// This helper deliberately bypasses TMEM so individual conversion tests can
/// isolate one source format without constructing a command stream.
#[cfg(test)]
pub(super) fn decode_current_texture(
    rdram: &[u8],
    tex: &TexState,
    segments: &[u32; 16],
    tile: usize,
    load: TextureLoad,
) -> Texture {
    let t = &tex.tiles[tile];
    // Tile extent from SETTILESIZE (S10.5 -> ÷4 texels), inclusive bounds.
    let (uls, ult, lrs, lrt) = (t.uls / 4, t.ult / 4, t.lrs / 4, t.lrt / 4);
    assert!(
        lrs >= uls && lrt >= ult,
        "texture tile {tile} has reversed extent ({uls}, {ult})..({lrs}, {lrt})"
    );
    let w = u32::from(lrs - uls + 1);
    let h = u32::from(lrt - ult + 1);
    assert!(
        w != 0 && h != 0 && w <= 1024 && h <= 1024,
        "texture tile {tile} has unsupported extent {w}x{h}"
    );
    let base = resolve_addr(segments, tex.timg_addr);
    let fmt = t.fmt;
    let siz = t.siz;
    let mut texels = vec![0u8; (w * h * 4) as usize];
    if matches!(load, TextureLoad::Tile { .. }) {
        assert_ne!(
            tex.timg_width, 0,
            "G_LOADTILE decoded before G_SETTIMG latched a source width"
        );
    }

    for ty in 0..h {
        for tx in 0..w {
            let texel_index = (ty * w + tx) as usize;
            let source_index = match load {
                TextureLoad::Block => texel_index,
                TextureLoad::Tile { source_x, source_y } => {
                    ((source_y + ty) * u32::from(tex.timg_width) + source_x + tx) as usize
                }
            };
            let rgba = match (fmt, siz) {
                (G_IM_FMT_RGBA, G_IM_SIZ_16B) => {
                    let px = read_u16(rdram, base + source_index * 2);
                    rgba5551_to_rgba8888(px)
                }
                (G_IM_FMT_RGBA, G_IM_SIZ_32B) => {
                    let o = base + source_index * 4;
                    [
                        read_u8(rdram, o),
                        read_u8(rdram, o + 1),
                        read_u8(rdram, o + 2),
                        read_u8(rdram, o + 3),
                    ]
                }
                (G_IM_FMT_YUV, G_IM_SIZ_16B) => {
                    // SGI RDP Command Summary, Set Tile/Load Tile notes:
                    // YUV images are byte-interleaved Y0,U,Y1,V and each
                    // adjacent Y pair shares its U/V chroma samples.
                    let pair = source_index / 2;
                    let pair_base = base + pair * 4;
                    let y_offset = if source_index & 1 == 0 { 0 } else { 2 };
                    [
                        read_u8(rdram, pair_base + y_offset),
                        read_u8(rdram, pair_base + 1),
                        read_u8(rdram, pair_base + 3),
                        255,
                    ]
                }
                (G_IM_FMT_IA, G_IM_SIZ_16B) => {
                    let o = base + source_index * 2;
                    ia16_to_rgba8888(read_u8(rdram, o), read_u8(rdram, o + 1))
                }
                (G_IM_FMT_IA, G_IM_SIZ_8B) => ia8_to_rgba8888(read_u8(rdram, base + source_index)),
                (G_IM_FMT_I, G_IM_SIZ_8B) | (G_IM_FMT_RGBA, G_IM_SIZ_8B) => {
                    // RGBA8 is not a nominal GBI format, but RT64's observed
                    // hardware path samples it identically to I8
                    // (`TextureDecoder.hlsli:68-75`).
                    i8_to_rgba8888(read_u8(rdram, base + source_index))
                }
                (G_IM_FMT_IA, G_IM_SIZ_4B) => {
                    let byte = read_u8(rdram, base + source_index / 2);
                    ia4_to_rgba8888(packed_nibble(byte, source_index))
                }
                (G_IM_FMT_I, G_IM_SIZ_4B) | (G_IM_FMT_RGBA, G_IM_SIZ_4B) => {
                    // RGBA4 likewise aliases I4 on hardware (RT64
                    // `TextureDecoder.hlsli:45-56`). OoT's real 250-swap
                    // C-boot trace exercises this otherwise-unsupported pair.
                    let byte = read_u8(rdram, base + source_index / 2);
                    i4_to_rgba8888(packed_nibble(byte, source_index))
                }
                (G_IM_FMT_CI, G_IM_SIZ_8B) => {
                    // RT64 `TextureDecoder.hlsli:174-184`: an 8-bit CI texel
                    // is the full TLUT index. OoT uses RGBA16 TLUTs only
                    // (`oot-decomp/docs/assets/images.md:63-64`).
                    let idx = read_u8(rdram, base + source_index) as usize;
                    palette_color(&tex.tlut, idx, "CI8")
                }
                (G_IM_FMT_CI, G_IM_SIZ_4B) => {
                    let byte = read_u8(rdram, base + source_index / 2);
                    // RT64 `TextureDecoder.hlsli:176-179`: CI4 prepends the
                    // tile's four-bit palette bank to the texel nibble in
                    // TMEM. A 16-entry G_LOADTLUT is stored by this decoder as
                    // a palette-local Vec (entry zero is that bank's first
                    // color), while a full TLUT remains globally indexed.
                    let nib = packed_nibble(byte, source_index) as usize;
                    let idx = if tex.tlut.len() <= 16 {
                        nib
                    } else {
                        ((t.palette as usize) << 4) | nib
                    };
                    palette_color(&tex.tlut, idx, "CI4")
                }
                _ => panic!("texture tile {tile} uses unsupported format {fmt} size {siz}"),
            };
            let o = texel_index * 4;
            texels[o..o + 4].copy_from_slice(&rgba);
        }
    }

    Texture {
        format: t.fmt,
        size: t.siz,
        width: w,
        height: h,
        texels: std::rc::Rc::new(texels),
        clamp_s: t.clamp_s,
        clamp_t: t.clamp_t,
        mirror_s: t.mirror_s,
        mirror_t: t.mirror_t,
        mask_s: t.mask_s,
        mask_t: t.mask_t,
        shift_s: t.shift_s,
        shift_t: t.shift_t,
        origin_s: t.uls as f32 / 4.0,
        origin_t: t.ult as f32 / 4.0,
        tmem: None,
        lod: None,
    }
}
