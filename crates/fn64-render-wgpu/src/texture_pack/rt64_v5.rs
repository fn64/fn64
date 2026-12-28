//! Admitted MIT RT64 v5 TMEM texture hash producer for evidence-backed M3
//! texture pack conversion.
//!
//! ## Clean-room provenance
//! - Algorithm: MIT [RT64](https://github.com/rt64/rt64) port-source revision
//!   `d9817c68ffd7328cd0af383af124971489366e18` (`docs/rt64/RT64-PORT-AUTHORITY.md`),
//!   `src/common/rt64_tmem_hasher.h` (`TMEMHasher::hash` at
//!   `CurrentHashVersion = 5`; file digest tracked in
//!   `docs/rt64/RT64-PORT-INVENTORY.md`).
//! - Hashing primitive: `xxhash-rust` (`xxh3`, BSL-1.0, allowed in `deny.toml`,
//!   locked at `0.8.15`).
//! - Exclusions: `src/tools/texture_hasher` (GPL-derived Rice helper) is
//!   strictly excluded. No standalone Rice hash is computed here.
//!
//! ## Admitted M3.1 v1 subset
//! Only the exact contiguous, unwrapped RGBA16 direct case with no TLUT is
//! admitted:
//! - `bound != 0`
//! - `format == ImageFormat::Rgba` (`G_IM_FMT_RGBA = 0`)
//! - `pixel_size == PixelSize::Bits16` (`G_IM_SIZ_16b = 2`)
//! - `lut_mode == TLUT_MODE_DISABLED` (`tlut = 0`)
//! - Exact original unclamped `TileBindingParams` (refuses any tile whose
//!   `SetTileSize` width would be modified by presentation row-stride clamping)
//! - Exact contiguous full rows: `tmem_bytes_per_row == draw_bytes_per_row`
//!   (`(line_words << 3) == ((width << 2) >> 1)`), so `needsToHashRowsIndividually`
//!   is `false` and rows neither pad nor overlap
//! - Unwrapped TMEM extent: `tmem_word_address < 512` and
//!   `(tmem_word_address * 8) + draw_bytes_total <= 4096`
//! - All hashed TMEM bytes marked valid in `TmemGpuProjection::validity_words`
//!
//! Every tile outside this admitted subset returns a typed [`Rt64V5Rejection`]
//! rather than guessing or falling back.

use xxhash_rust::xxh3::Xxh3;

use crate::tmem::{
    TileBindingParams, TmemGpuProjection, TLUT_MODE_DISABLED,
};

use super::decode_tile::{resolve_tile_geometry, ResolvedTileGeometry, MAX_N64_TILE_DIM};

/// RT64 `TMEMHasher::CurrentHashVersion` verified against port authority
/// `d9817c68ffd7328cd0af383af124971489366e18`.
pub const RT64_V5_HASH_VERSION: u32 = 5;

const G_IM_FMT_RGBA: u8 = 0;
const G_IM_SIZ_16B: u8 = 2;
const TMEM_BYTES: usize = 4096;
const TMEM_MAX_WORDS: u32 = 512;

/// Typed refusal when an original bound tile lies outside the admitted M3.1
/// MIT RT64 v5 subset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rt64V5Rejection {
    UnboundTile,
    UnsupportedFormatOrSize {
        format: u32,
        pixel_size: u32,
    },
    TlutEnabled {
        lut_mode: u32,
    },
    PresentationClampedTile,
    InvalidGeometry,
    NonContiguousRowStride {
        draw_bytes_per_row: u32,
        tmem_bytes_per_row: u32,
    },
    TmemAddressOutOfRange {
        tmem_word_address: u32,
    },
    WrappedTmem {
        tmem_offset: usize,
        draw_bytes_total: usize,
    },
    UnwrittenTmemByte {
        address: u16,
    },
}

/// Verified RT64 v5 hash output for one admitted original TMEM tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rt64V5Hash {
    pub hash: u64,
    pub geometry: ResolvedTileGeometry,
    pub tmem_offset: usize,
    pub draw_bytes_total: usize,
}

impl Rt64V5Hash {
    /// Lowercase 16-hex-digit canonical representation preserving leading zeros.
    pub fn to_hex(self) -> String {
        format_rt64_hash_hex(self.hash)
    }
}

/// Format a 64-bit RT64 hash as 16 lowercase hex digits preserving leading zeros.
pub fn format_rt64_hash_hex(hash: u64) -> String {
    format!("{hash:016x}")
}

fn tmem_byte_is_valid(tmem: &TmemGpuProjection, addr: usize) -> bool {
    let word = addr >> 5;
    let bit = addr & 31;
    tmem.validity_words
        .get(word)
        .is_some_and(|w| ((w >> bit) & 1) != 0)
}

/// Compute the MIT RT64 v5 64-bit XXH3 tile hash for one admitted original
/// unwrapped RGBA16 (no TLUT) TMEM tile.
///
/// Callers MUST pass the exact original `TileBindingParams` before any
/// presentation-only clamping (`with_presentation_row_stride_clamp`).
pub fn compute_admitted_rt64_v5_hash(
    tmem: &TmemGpuProjection,
    original_tile: TileBindingParams,
) -> Result<Rt64V5Hash, Rt64V5Rejection> {
    if original_tile.bound == 0 {
        return Err(Rt64V5Rejection::UnboundTile);
    }
    if original_tile.lut_mode != TLUT_MODE_DISABLED {
        return Err(Rt64V5Rejection::TlutEnabled {
            lut_mode: original_tile.lut_mode,
        });
    }
    if original_tile.format != u32::from(G_IM_FMT_RGBA)
        || original_tile.pixel_size != u32::from(G_IM_SIZ_16B)
    {
        return Err(Rt64V5Rejection::UnsupportedFormatOrSize {
            format: original_tile.format,
            pixel_size: original_tile.pixel_size,
        });
    }
    // Refuse if presentation clamping would alter this tile's SetTileSize width.
    if original_tile.with_presentation_row_stride_clamp() != original_tile {
        return Err(Rt64V5Rejection::PresentationClampedTile);
    }
    let geometry =
        resolve_tile_geometry(original_tile).map_err(|_| Rt64V5Rejection::InvalidGeometry)?;
    if geometry.width == 0
        || geometry.height == 0
        || geometry.width > MAX_N64_TILE_DIM
        || geometry.height > MAX_N64_TILE_DIM
    {
        return Err(Rt64V5Rejection::InvalidGeometry);
    }
    let width_u16 = u16::try_from(geometry.width).map_err(|_| Rt64V5Rejection::InvalidGeometry)?;
    let height_u16 =
        u16::try_from(geometry.height).map_err(|_| Rt64V5Rejection::InvalidGeometry)?;
    let line_u16 =
        u16::try_from(original_tile.line_words).map_err(|_| Rt64V5Rejection::InvalidGeometry)?;

    // Exact MIT RT64 `drawBytesPerRow` and `tmemBytesPerRow` for RGBA16:
    // `drawBytesPerRow = max((width << G_IM_SIZ_16b) >> 1, 1) = width * 2`
    // `tmemBytesPerRow = line << 3 = line * 8`
    let draw_bytes_per_row = ((geometry.width << u32::from(G_IM_SIZ_16B)) >> 1).max(1);
    let tmem_bytes_per_row = u32::from(line_u16) << 3;
    if tmem_bytes_per_row != draw_bytes_per_row {
        return Err(Rt64V5Rejection::NonContiguousRowStride {
            draw_bytes_per_row,
            tmem_bytes_per_row,
        });
    }

    if original_tile.tmem_word_address >= TMEM_MAX_WORDS {
        return Err(Rt64V5Rejection::TmemAddressOutOfRange {
            tmem_word_address: original_tile.tmem_word_address,
        });
    }
    let tmem_offset = (original_tile.tmem_word_address as usize) << 3;
    let draw_bytes_total = (tmem_bytes_per_row as usize)
        .checked_mul(usize::from(height_u16 - 1))
        .and_then(|prefix| prefix.checked_add(draw_bytes_per_row as usize))
        .ok_or(Rt64V5Rejection::InvalidGeometry)?;
    let tmem_end = tmem_offset
        .checked_add(draw_bytes_total)
        .ok_or(Rt64V5Rejection::InvalidGeometry)?;
    if tmem_end > TMEM_BYTES {
        return Err(Rt64V5Rejection::WrappedTmem {
            tmem_offset,
            draw_bytes_total,
        });
    }

    // Never hash unwritten/power-on TMEM bytes.
    for addr in tmem_offset..tmem_end {
        if !tmem_byte_is_valid(tmem, addr) {
            return Err(Rt64V5Rejection::UnwrittenTmemByte {
                address: addr as u16,
            });
        }
    }

    // Exact MIT RT64 v5 non-row-split, non-wrapped, non-TLUT XXH3-64 update
    // sequence (`rt64_tmem_hasher.h:129-195`), using explicit little-endian
    // wire encoding matching x86_64/arm64 hosts.
    let tlut_u32 = 0u32;
    let mut hasher = Xxh3::new();
    hasher.update(&tmem.bytes[tmem_offset..tmem_end]);
    hasher.update(&width_u16.to_le_bytes());
    hasher.update(&height_u16.to_le_bytes());
    hasher.update(&tlut_u32.to_le_bytes());
    hasher.update(&line_u16.to_le_bytes());
    hasher.update(&[G_IM_SIZ_16B]);
    hasher.update(&[G_IM_FMT_RGBA]);
    let hash = hasher.digest();

    Ok(Rt64V5Hash {
        hash,
        geometry,
        tmem_offset,
        draw_bytes_total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use xxhash_rust::xxh3::xxh3_64;

    fn valid_rgba16_projection(tmem_offset: usize, data: &[u8]) -> TmemGpuProjection {
        let mut proj = TmemGpuProjection {
            bytes: [0u8; TMEM_BYTES],
            validity_words: [0u32; TMEM_BYTES / 32],
        };
        for (i, &b) in data.iter().enumerate() {
            let addr = tmem_offset + i;
            proj.bytes[addr] = b;
            proj.validity_words[addr >> 5] |= 1u32 << (addr & 31);
        }
        proj
    }

    fn rgba16_tile(tmem_word: u32, line_words: u32, width: u32, height: u32) -> TileBindingParams {
        TileBindingParams {
            tmem_word_address: tmem_word,
            line_words,
            mask_s: 0,
            shift_s: 0,
            mode_s_mirror: 0,
            mode_s_clamp: 1,
            mask_t: 0,
            shift_t: 0,
            mode_t_mirror: 0,
            mode_t_clamp: 1,
            low_s: 0,
            low_t: 0,
            high_s: (width - 1) << 2,
            high_t: (height - 1) << 2,
            bound: 1,
            format: 0,
            pixel_size: 2,
            palette: 0,
            lut_mode: TLUT_MODE_DISABLED,
            reserved_zero: 0,
        }
    }

    #[test]
    fn admitted_rgba16_matches_independent_one_shot_xxh3_vector() {
        // 4x2 RGBA16 tile: line = 1 (8 bytes/row == 4 * 2), 16 bytes total at TMEM offset 0x10 (word 2).
        let pixels: [u8; 16] = [
            0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC,
            0xDE, 0xF1,
        ];
        let proj = valid_rgba16_projection(16, &pixels);
        let tile = rgba16_tile(2, 1, 4, 2);

        let result = compute_admitted_rt64_v5_hash(&proj, tile).expect("admitted RGBA16 tile");
        assert_eq!(result.geometry.width, 4);
        assert_eq!(result.geometry.height, 2);
        assert_eq!(result.tmem_offset, 16);
        assert_eq!(result.draw_bytes_total, 16);

        // Independent concatenation of exact MIT RT64 v5 hash inputs.
        let mut expected_input = Vec::new();
        expected_input.extend_from_slice(&pixels);
        expected_input.extend_from_slice(&4u16.to_le_bytes()); // width
        expected_input.extend_from_slice(&2u16.to_le_bytes()); // height
        expected_input.extend_from_slice(&0u32.to_le_bytes()); // tlut
        expected_input.extend_from_slice(&1u16.to_le_bytes()); // line
        expected_input.push(2u8); // G_IM_SIZ_16b
        expected_input.push(0u8); // G_IM_FMT_RGBA
        let expected_hash = xxh3_64(&expected_input);

        assert_eq!(result.hash, expected_hash);
        assert_eq!(result.to_hex().len(), 16);
        assert_eq!(result.to_hex(), format!("{expected_hash:016x}"));
    }

    #[test]
    fn refuses_mismatched_stride_and_presentation_clamped_tile() {
        let pixels = vec![0xAAu8; 64];
        let proj = valid_rgba16_projection(0, &pixels);

        // Stride too wide (line=2 => 16 bytes/row, width=4 => 8 bytes/row)
        let wide_stride = rgba16_tile(0, 2, 4, 2);
        assert_eq!(
            compute_admitted_rt64_v5_hash(&proj, wide_stride),
            Err(Rt64V5Rejection::NonContiguousRowStride {
                draw_bytes_per_row: 8,
                tmem_bytes_per_row: 16,
            })
        );

        // Width wider than line stride on multi-row tile => presentation-clamped refusal
        let clamped_tile = rgba16_tile(0, 1, 8, 2);
        assert_eq!(
            compute_admitted_rt64_v5_hash(&proj, clamped_tile),
            Err(Rt64V5Rejection::PresentationClampedTile)
        );
    }

    #[test]
    fn refuses_wrapped_tmem_tlut_non_rgba16_and_unwritten_bytes() {
        let pixels = vec![0x55u8; 16];
        let proj = valid_rgba16_projection(4088, &pixels[..8]);
        // Starts at word 511 (byte 4088), needs 16 bytes -> wraps past 4096.
        let wrapped = rgba16_tile(511, 1, 4, 2);
        assert_eq!(
            compute_admitted_rt64_v5_hash(&proj, wrapped),
            Err(Rt64V5Rejection::WrappedTmem {
                tmem_offset: 4088,
                draw_bytes_total: 16,
            })
        );

        let full_proj = valid_rgba16_projection(0, &pixels);
        let mut tlut_tile = rgba16_tile(0, 1, 4, 2);
        tlut_tile.lut_mode = 2;
        assert_eq!(
            compute_admitted_rt64_v5_hash(&full_proj, tlut_tile),
            Err(Rt64V5Rejection::TlutEnabled { lut_mode: 2 })
        );

        let mut ci4_tile = rgba16_tile(0, 1, 4, 2);
        ci4_tile.format = 2;
        ci4_tile.pixel_size = 0;
        assert_eq!(
            compute_admitted_rt64_v5_hash(&full_proj, ci4_tile),
            Err(Rt64V5Rejection::UnsupportedFormatOrSize {
                format: 2,
                pixel_size: 0,
            })
        );

        // Unwritten byte at address 15
        let partial_proj = valid_rgba16_projection(0, &pixels[..15]);
        assert_eq!(
            compute_admitted_rt64_v5_hash(&partial_proj, rgba16_tile(0, 1, 4, 2)),
            Err(Rt64V5Rejection::UnwrittenTmemByte { address: 15 })
        );
    }
}
