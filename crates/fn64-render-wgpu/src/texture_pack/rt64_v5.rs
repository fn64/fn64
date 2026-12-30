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
//! - TLUT bits and upload selection: the same pin's `src/shared/rt64_other_mode.h`,
//!   `src/hle/rt64_state.cpp` and `src/hle/rt64_rdp_tmem.cpp`. Raw-TMEM uploads
//!   and tiles with different presentation geometry cannot prove a tile ID.

use std::ops::Range;
use xxhash_rust::xxh3::Xxh3;

use super::decode_tile::{resolve_tile_geometry, ResolvedTileGeometry};
use crate::tmem::{
    TileBindingParams, TmemGpuProjection, TLUT_MODE_DISABLED, TLUT_MODE_IA16, TLUT_MODE_RGBA16,
};

pub const RT64_V5_HASH_VERSION: u32 = 5;
const TMEM_BYTES: usize = fn64_render_ir::TMEM_BYTES as usize;
const HALF: usize = TMEM_BYTES / 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rt64V5Rejection {
    UnboundTile,
    UnsupportedFormatOrSize { format: u32, pixel_size: u32 },
    UnsupportedLutMode { lut_mode: u32 },
    PresentationClampedTile,
    InvalidGeometry,
    GeometryMismatch,
    TmemAddressOutOfRange { tmem_word_address: u32 },
    RawTmemRequired,
    UnwrittenTmemByte { address: u16 },
}

/// Verified RT64 v5 hash output for one admitted original TMEM tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rt64V5Hash {
    pub hash: u64,
    /// XXH3 of the used TLUT replicas in the same order as the v5 input.
    pub tlut_hash: Option<u64>,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum V5Layout {
    Direct,
    SplitRgba32,
    Indexed { palette_base: usize },
}

struct V5Tile {
    layout: V5Layout,
    geometry: ResolvedTileGeometry,
    offset: usize,
    stride: usize,
    row_bytes: usize,
    span: usize,
    bank_size: usize,
    format: u8,
    size: u8,
    tlut: u32,
}

fn axis(low: u32, high: u32, clamp: u32, mask: u32) -> Result<u32, Rt64V5Rejection> {
    if mask > 15 || low > 0xfff || high > 0xfff {
        return Err(Rt64V5Rejection::InvalidGeometry);
    }
    let unbounded = u32::from(u16::MAX);
    let extent = if clamp != 0 || mask == 0 {
        let delta = high
            .checked_sub(low)
            .ok_or(Rt64V5Rejection::InvalidGeometry)?;
        (delta + 4) / 4
    } else {
        unbounded
    };
    Ok(extent.min(if mask == 0 { unbounded } else { 1 << mask }))
}

impl V5Tile {
    fn parse(tile: TileBindingParams) -> Result<Self, Rt64V5Rejection> {
        use Rt64V5Rejection as Reject;
        if tile.bound == 0 {
            return Err(Reject::UnboundTile);
        }
        if tile.tmem_word_address >= 512 {
            return Err(Reject::TmemAddressOutOfRange {
                tmem_word_address: tile.tmem_word_address,
            });
        }
        if tile.line_words >= 512 || tile.palette > 15 {
            return Err(Reject::InvalidGeometry);
        }
        let layout = match (tile.lut_mode, tile.format, tile.pixel_size) {
            (TLUT_MODE_DISABLED, 0, 3) => V5Layout::SplitRgba32,
            (TLUT_MODE_DISABLED, 0, 2)
            | (TLUT_MODE_DISABLED, 3, 0..=2)
            | (TLUT_MODE_DISABLED, 4, 0..=1) => V5Layout::Direct,
            (TLUT_MODE_RGBA16 | TLUT_MODE_IA16, 2..=4, 0..=1) => {
                let palette = if tile.pixel_size == 0 {
                    tile.palette as usize
                } else {
                    0
                };
                V5Layout::Indexed {
                    palette_base: HALF + palette * 128,
                }
            }
            (TLUT_MODE_DISABLED, format, pixel_size) => {
                return Err(Reject::UnsupportedFormatOrSize { format, pixel_size })
            }
            (lut_mode, _, _) => return Err(Reject::UnsupportedLutMode { lut_mode }),
        };
        let width = axis(tile.low_s, tile.high_s, tile.mode_s_clamp, tile.mask_s)?;
        let height = axis(tile.low_t, tile.high_t, tile.mode_t_clamp, tile.mask_t)?;
        if tile.with_presentation_row_stride_clamp() != tile {
            return Err(Reject::PresentationClampedTile);
        }
        let geometry = resolve_tile_geometry(tile).map_err(|_| Reject::InvalidGeometry)?;
        if (geometry.width, geometry.height) != (width, height) {
            return Err(Reject::GeometryMismatch);
        }
        let bank_size = if layout == V5Layout::Direct {
            TMEM_BYTES
        } else {
            HALF
        };
        let offset = (tile.tmem_word_address as usize * 8) & (bank_size - 1);
        let stride = tile.line_words as usize * 8;
        // Bounds above and resolve_tile_geometry limit each axis to 1024.
        // requiresRawTMEM uses the *unrounded* final row, even for 1x1 I4.
        let last = ((width as usize) << tile.pixel_size.min(2)) >> 1;
        let prefix = stride * (height as usize - 1);
        if prefix + last > bank_size {
            return Err(Reject::RawTmemRequired);
        }
        let row_bytes = last.max(1);
        Ok(Self {
            layout,
            geometry,
            offset,
            stride,
            row_bytes,
            span: prefix + row_bytes,
            bank_size,
            format: tile.format as u8,
            size: tile.pixel_size as u8,
            tlut: tile.lut_mode << 14,
        })
    }

    fn visit_texels(
        &self,
        mut emit: impl FnMut(Range<usize>) -> Result<(), Rt64V5Rejection>,
    ) -> Result<(), Rt64V5Rejection> {
        let banks = if self.layout == V5Layout::SplitRgba32 {
            2
        } else {
            1
        };
        for bank in 0..banks {
            let mut visit = |start: usize, mut len: usize, odd: bool| {
                let mut base = start & (self.bank_size - 1);
                let suffix = self.bank_size - base;
                if len > suffix {
                    emit(bank * HALF + base..bank * HALF + self.bank_size)?;
                    len = (len - suffix).min(base);
                    base = 0;
                }
                base += bank * HALF;
                // Odd rows swap word halves. v5 emits selected bytes in
                // physical order, so only a partial final word needs splitting.
                let tail = if odd { len % 8 } else { 0 };
                let word = base + len - tail;
                let end = word + tail.saturating_sub(4);
                if end > base {
                    emit(base..end)?;
                }
                if tail != 0 {
                    emit(word + 4..word + 4 + tail.min(4))?;
                }
                Ok(())
            };
            if self.stride > self.row_bytes {
                for row in 0..self.geometry.height as usize {
                    visit(
                        self.offset + row * self.stride,
                        self.row_bytes,
                        row % 2 != 0,
                    )?;
                }
            } else {
                visit(self.offset, self.span, false)?;
            }
        }
        Ok(())
    }
}

fn validated_bytes(
    tmem: &TmemGpuProjection,
    range: Range<usize>,
) -> Result<&[u8], Rt64V5Rejection> {
    for addr in range.clone() {
        if tmem.validity_words[addr / 32] & (1 << (addr % 32)) == 0 {
            return Err(Rt64V5Rejection::UnwrittenTmemByte {
                address: addr as u16,
            });
        }
    }
    Ok(&tmem.bytes[range])
}

/// Hash the physical bytes of an original binding before presentation clamping.
/// Automatic association additionally requires a successful native decode.
pub fn compute_admitted_rt64_v5_hash(
    tmem: &TmemGpuProjection,
    original_tile: TileBindingParams,
) -> Result<Rt64V5Hash, Rt64V5Rejection> {
    let tile = V5Tile::parse(original_tile)?;
    let mut hasher = Xxh3::new();
    let mut indices = [0u64; 4];
    tile.visit_texels(|range| {
        let bytes = validated_bytes(tmem, range)?;
        hasher.update(bytes);
        if matches!(tile.layout, V5Layout::Indexed { .. }) {
            for &byte in bytes {
                if tile.size == 0 {
                    indices[0] |= (1 << (byte >> 4)) | (1 << (byte & 15));
                } else {
                    indices[usize::from(byte >> 6)] |= 1 << (byte & 63);
                }
            }
        }
        Ok(())
    })?;
    let mut tlut_hash = None;
    if let V5Layout::Indexed { palette_base } = tile.layout {
        let mut palette = Xxh3::new();
        for (group, mut used) in indices.into_iter().enumerate() {
            while used != 0 {
                let index = group * 64 + used.trailing_zeros() as usize;
                let start = palette_base + 8 * index;
                let entry = validated_bytes(tmem, start..start + 8)?;
                hasher.update(entry);
                palette.update(entry);
                used &= used - 1;
            }
        }
        tlut_hash = Some(palette.digest());
    }
    hasher.update(&(tile.geometry.width as u16).to_le_bytes());
    hasher.update(&(tile.geometry.height as u16).to_le_bytes());
    hasher.update(&tile.tlut.to_le_bytes());
    hasher.update(&(original_tile.line_words as u16).to_le_bytes());
    hasher.update(&[tile.size, tile.format]);

    Ok(Rt64V5Hash {
        hash: hasher.digest(),
        tlut_hash,
        geometry: tile.geometry,
        tmem_offset: tile.offset,
        draw_bytes_total: tile.span,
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

    fn patterned() -> TmemGpuProjection {
        TmemGpuProjection {
            bytes: std::array::from_fn(|i| (37 * i + 13 * (i >> 8) + 7) as u8),
            validity_words: [u32::MAX; 128],
        }
    }

    #[test]
    fn direct_and_split_v5_vectors() {
        // Golden XXH3-64 of hand-listed physical spans and the 12-byte trailer.
        for (format, pixel_size, width, line, word, expected) in [
            (0, 2, 4, 1, 2, "9b03a366f04743d3"),
            (3, 0, 7, 1, 0, "cc3108678be4a818"),
            (3, 1, 6, 1, 0, "8ad6f9602c77d802"),
            (3, 2, 7, 2, 0, "6815ab48ef1c42e3"),
            (4, 0, 1, 1, 0, "7a385798702c20ae"),
            (4, 1, 8, 1, 511, "a12ed23a2aa9560a"),
            (0, 3, 3, 1, 0, "b91cb8998fff73de"),
            (0, 3, 4, 1, 255, "0cbef73e580e260b"),
        ] {
            let tile = TileBindingParams {
                format,
                pixel_size,
                ..rgba16_tile(word, line, width, 2)
            };
            let result = compute_admitted_rt64_v5_hash(&patterned(), tile).unwrap();
            assert_eq!(result.to_hex(), expected, "{tile:?}");
        }
    }

    #[test]
    fn indexed_v5_vectors_use_shifted_lut_bits_and_sorted_distinct_entries() {
        let mut tmem = patterned();
        tmem.bytes[..3].copy_from_slice(&[0xf1, 0x13, 0x31]);
        tmem.bytes[12..15].copy_from_slice(&[0x11, 0x73, 0x7f]);
        let ci4 = TileBindingParams {
            format: 2,
            pixel_size: 0,
            palette: 3,
            lut_mode: 2,
            ..rgba16_tile(0, 1, 6, 2)
        };
        let check = |tmem: &TmemGpuProjection, tile, expected| {
            assert_eq!(
                compute_admitted_rt64_v5_hash(tmem, tile).unwrap().to_hex(),
                expected
            );
        };
        check(&tmem, ci4, "1096f63774f9378f");
        check(
            &tmem,
            TileBindingParams { lut_mode: 3, ..ci4 },
            "eb258cec8d4e8765",
        );

        let mut tmem = patterned();
        tmem.bytes[..8].copy_from_slice(&0x0123456789abcdefu64.to_be_bytes());
        check(
            &tmem,
            TileBindingParams {
                palette: 15,
                high_s: 60,
                high_t: 0,
                ..ci4
            },
            "26d7f58e53d9d777",
        );

        let ci8 = TileBindingParams {
            pixel_size: 1,
            high_s: 28,
            high_t: 0,
            lut_mode: 3,
            ..ci4
        };
        tmem.bytes[..8].copy_from_slice(&[0xff, 0, 0x40, 0x3f, 0x40, 0xc0, 0x7f, 0x80]);
        check(&tmem, ci8, "20a6762f3ed5ab69");
        for (i, byte) in tmem.bytes[..64].iter_mut().enumerate() {
            *byte = 127 - i as u8;
        }
        check(
            &tmem,
            TileBindingParams {
                line_words: 8,
                high_s: 252,
                lut_mode: 2,
                ..ci8
            },
            "f4f2a6cf6b05b38c",
        );
    }

    #[test]
    fn row_visitor_matches_physical_order_across_wrap_and_all_odd_tails() {
        for width in 8..=16 {
            for word in [0, 508, 511] {
                let tile = TileBindingParams {
                    format: 4,
                    pixel_size: 1,
                    ..rgba16_tile(word, 3, width, 3)
                };
                let mut actual = Vec::new();
                V5Tile::parse(tile)
                    .unwrap()
                    .visit_texels(|range| {
                        actual.extend(range);
                        Ok(())
                    })
                    .unwrap();
                let mut expected = Vec::new();
                for row in 0..3 {
                    let mut columns: Vec<_> = (0..width).map(|x| x ^ (row % 2 * 4)).collect();
                    columns.sort_unstable();
                    expected.extend(
                        columns
                            .into_iter()
                            .map(|x| ((word * 8 + row * 24 + x) % 4096) as usize),
                    );
                }
                assert_eq!(actual, expected, "{tile:?}");
            }
        }
    }

    #[test]
    fn overlap_zero_line_and_padding_follow_physical_spans() {
        let mut proj = patterned();
        for line in [0, 1] {
            let tile = TileBindingParams {
                mask_s: 3,
                ..rgba16_tile(0, line, 8, 2)
            };
            let mut addresses = Vec::new();
            V5Tile::parse(tile)
                .unwrap()
                .visit_texels(|range| {
                    addresses.extend(range);
                    Ok(())
                })
                .unwrap();
            assert_eq!(addresses, (0..16 + line as usize * 8).collect::<Vec<_>>());
        }
        let padded = rgba16_tile(0, 2, 4, 2);
        let result = compute_admitted_rt64_v5_hash(&proj, padded).unwrap();
        assert_eq!(result.draw_bytes_total, 24);
        proj.bytes[8..16].fill(0);
        proj.validity_words[0] &= !0xff00;
        assert_eq!(compute_admitted_rt64_v5_hash(&proj, padded), Ok(result));
        proj.validity_words[0] &= !(1 << 16);
        assert_eq!(
            compute_admitted_rt64_v5_hash(&proj, padded),
            Err(Rt64V5Rejection::UnwrittenTmemByte { address: 16 })
        );
    }

    #[test]
    fn only_used_palette_entries_and_both_split_banks_require_valid_bytes() {
        let mut tmem = patterned();
        tmem.bytes[..8].fill(0x11);
        let ci4 = TileBindingParams {
            format: 2,
            pixel_size: 0,
            lut_mode: 2,
            ..rgba16_tile(0, 1, 16, 1)
        };
        let rgba32 = TileBindingParams {
            pixel_size: 3,
            ..rgba16_tile(0, 1, 4, 1)
        };
        for tile in [ci4, rgba32] {
            let alias = TileBindingParams {
                tmem_word_address: 256,
                ..tile
            };
            assert_eq!(
                compute_admitted_rt64_v5_hash(&tmem, tile).unwrap(),
                compute_admitted_rt64_v5_hash(&tmem, alias).unwrap()
            );
        }
        let expected = compute_admitted_rt64_v5_hash(&tmem, ci4).unwrap();
        for format in [3, 4] {
            let alias = TileBindingParams { format, ..ci4 };
            assert_ne!(
                compute_admitted_rt64_v5_hash(&tmem, alias).unwrap(),
                expected
            );
        }
        tmem.bytes[2048] ^= 1;
        tmem.validity_words[64] &= !1;
        assert_eq!(compute_admitted_rt64_v5_hash(&tmem, ci4), Ok(expected));
        assert_eq!(
            compute_admitted_rt64_v5_hash(&tmem, rgba32),
            Err(Rt64V5Rejection::UnwrittenTmemByte { address: 2048 })
        );
        tmem.validity_words[64] &= !(1 << 15);
        assert_eq!(
            compute_admitted_rt64_v5_hash(&tmem, ci4),
            Err(Rt64V5Rejection::UnwrittenTmemByte { address: 2063 })
        );
    }

    #[test]
    fn raw_upload_geometry_and_unsupported_formats_are_refused() {
        use Rt64V5Rejection::*;
        let base = rgba16_tile(0, 1, 4, 2);
        let check = |tile, reason| {
            assert_eq!(
                compute_admitted_rt64_v5_hash(&patterned(), tile),
                Err(reason)
            )
        };
        check(rgba16_tile(0, 1, 8, 2), PresentationClampedTile);
        check(
            TileBindingParams {
                mask_s: 10,
                mask_t: 10,
                ..rgba16_tile(0, 82, 1024, 1024)
            },
            RawTmemRequired,
        );
        check(
            TileBindingParams {
                low_s: 3,
                high_s: 4,
                ..base
            },
            GeometryMismatch,
        );
        check(
            TileBindingParams {
                mask_t: 11,
                mode_t_clamp: 0,
                ..base
            },
            GeometryMismatch,
        );
        for tile in [
            TileBindingParams {
                line_words: 512,
                ..base
            },
            TileBindingParams {
                palette: 16,
                ..base
            },
            TileBindingParams { mask_s: 16, ..base },
            TileBindingParams {
                low_t: 1,
                high_t: 0,
                ..base
            },
        ] {
            check(tile, InvalidGeometry);
        }
        check(TileBindingParams { bound: 0, ..base }, UnboundTile);
        check(
            TileBindingParams {
                tmem_word_address: 512,
                ..base
            },
            TmemAddressOutOfRange {
                tmem_word_address: 512,
            },
        );
        for lut_mode in [1, 2, 3, 4] {
            check(
                TileBindingParams { lut_mode, ..base },
                UnsupportedLutMode { lut_mode },
            );
        }
        for (format, pixel_size) in [(0, 0), (1, 2), (2, 0), (2, 1), (3, 3), (4, 2), (5, 0)] {
            check(
                TileBindingParams {
                    format,
                    pixel_size,
                    ..base
                },
                UnsupportedFormatOrSize { format, pixel_size },
            );
        }

        let mut narrow = TileBindingParams {
            pixel_size: 0,
            format: 4,
            ..rgba16_tile(0, 256, 1, 3)
        };
        assert_eq!(
            compute_admitted_rt64_v5_hash(&patterned(), narrow)
                .unwrap()
                .draw_bytes_total,
            4097
        );
        narrow.high_s = 4;
        check(narrow, RawTmemRequired);
    }
}
