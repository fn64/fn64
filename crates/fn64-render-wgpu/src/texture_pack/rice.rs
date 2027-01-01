//! Clean-room Rice / GlideN64 texture filename parser, TMEM tile CRC-32 +
//! palette hash producer, and paired `_rgb` + `_a` RGBA8 merger.
//!
//! ## Clean-room provenance
//! - Checksum primitive: standard IEEE 802.3 CRC-32 (`crc32fast`, MIT/Apache-2.0,
//!   already locked in workspace `Cargo.lock`).
//! - Tile layout & TMEM decoding: fn64's own N64 TMEM hardware layout
//!   (`crate::tmem`, SGI N64 Programming Manual §13.8 — odd-row 32-bit word
//!   swap, split-bank RGBA32, quadricated 16-bit TLUT entries).
//! - Filename grammar: public community Rice / GlideN64 naming convention
//!   `<INTERNAL_NAME>#<CRC>#<FMT>#<SIZ>[#<PAL_CRC>][_all|_ciByRGBA|_rgb|_a].{png,dds}`.
//!
//! Strictly `Presentation`-scoped: never writes guest RDRAM, never alters CPU
//! rasterizers, and never perturbs `SimulationStateDigest`.

use std::fmt;

use crc32fast::Hasher as Crc32Hasher;

use crate::state::{ImageFormat, PixelSize, TextureLutMode};
use crate::tmem::{
    TileBindingParams, TmemGpuProjection, TLUT_MODE_IA16, TLUT_MODE_RGBA16,
};

use super::decode_tile::{resolve_tile_geometry, ResolvedTileGeometry};
use super::{DecodedTexture, TextureOverrideFormat, TexturePackError};

const TMEM_BYTES: usize = fn64_render_ir::TMEM_BYTES as usize;
const TMEM_HALF: usize = TMEM_BYTES / 2;

/// Normalized Rice / GlideN64 texture lookup key.
///
/// Matches `<CRC>#<FMT>#<SIZ>[#<PAL_CRC>]` independently of the pack's
/// `<INTERNAL_NAME>` prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RiceTextureKey {
    pub tex_crc: u32,
    pub fmt: u8,
    pub siz: u8,
    pub pal_crc: Option<u32>,
}

impl RiceTextureKey {
    /// Canonical lowercase representation `<8hex>#<fmt>#<siz>[#<8hex>]`.
    pub fn canonical_string(self) -> String {
        match self.pal_crc {
            Some(pal) => format!("{:08x}#{}#{}#{:08x}", self.tex_crc, self.fmt, self.siz, pal),
            None => format!("{:08x}#{}#{}", self.tex_crc, self.fmt, self.siz),
        }
    }

    /// Return the palette-less variant of this key (used to match `_ciByRGBA`
    /// or bare CI overrides when no palette-specific override exists).
    pub const fn without_palette(self) -> Self {
        Self {
            pal_crc: None,
            ..self
        }
    }
}

impl fmt::Display for RiceTextureKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_string())
    }
}

/// Suffix variant of a community Rice / GlideN64 texture filename.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RiceImageVariant {
    /// `_all.{png,dds}` — combined RGBA image.
    All,
    /// `_ciByRGBA.{png,dds}` or `_allciByRGBA.{png,dds}` — full RGBA replacement
    /// for a color-indexed tile.
    CiByRgba,
    /// No suffix (`<NAME>#<CRC>#<FMT>#<SIZ>[#<PAL_CRC>].{png,dds}`).
    Bare,
    /// `_rgb.{png,dds}` — RGB channels (optionally paired with `_a`).
    Rgb,
    /// `_a.{png,dds}` — grayscale alpha plane (optionally paired with `_rgb`).
    Alpha,
}

/// Parsed Rice / GlideN64 filename metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRiceTextureName {
    pub internal_name: String,
    pub key: RiceTextureKey,
    pub variant: RiceImageVariant,
    pub format: TextureOverrideFormat,
}

/// Rice CRC-32 + optional palette CRC-32 computed from a bound N64 TMEM tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RiceTileHash {
    pub primary: RiceTextureKey,
    /// Palette-less lookup fallback for CI tiles (`_ciByRGBA` / bare keys).
    pub fallback_no_pal: Option<RiceTextureKey>,
    pub geometry: ResolvedTileGeometry,
}

fn parse_hex_u32_exact8(token: &str) -> Option<u32> {
    if token.len() != 8 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(token, 16).ok()
}

fn parse_single_digit_max(token: &str, max: u8) -> Option<u8> {
    if token.len() != 1 {
        return None;
    }
    let b = token.as_bytes()[0];
    if !b.is_ascii_digit() {
        return None;
    }
    let v = b - b'0';
    (v <= max).then_some(v)
}

/// Parse the database / `rt64.json` Rice identifier `<8hex>#<fmt>#<siz>[#<8hex>]`.
pub fn parse_rice_database_key(raw: &str) -> Result<RiceTextureKey, TexturePackError> {
    let parts: Vec<&str> = raw.split('#').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return Err(TexturePackError::RiceCodec(format!(
            "invalid Rice key {raw:?}: expected 3 or 4 '#'-separated fields"
        )));
    }
    let tex_crc = parse_hex_u32_exact8(parts[0]).ok_or_else(|| {
        TexturePackError::RiceCodec(format!(
            "invalid Rice texture CRC {:?} (expected 8 hex digits)",
            parts[0]
        ))
    })?;
    let fmt = parse_single_digit_max(parts[1], 4).ok_or_else(|| {
        TexturePackError::RiceCodec(format!(
            "invalid Rice format {:?} (expected 0..=4)",
            parts[1]
        ))
    })?;
    let siz = parse_single_digit_max(parts[2], 3).ok_or_else(|| {
        TexturePackError::RiceCodec(format!(
            "invalid Rice pixel size {:?} (expected 0..=3)",
            parts[2]
        ))
    })?;
    let pal_crc = if parts.len() == 4 {
        Some(parse_hex_u32_exact8(parts[3]).ok_or_else(|| {
            TexturePackError::RiceCodec(format!(
                "invalid Rice palette CRC {:?} (expected 8 hex digits)",
                parts[3]
            ))
        })?)
    } else {
        None
    };
    Ok(RiceTextureKey {
        tex_crc,
        fmt,
        siz,
        pal_crc,
    })
}

/// Parse a community Rice / GlideN64 texture filename:
/// `<INTERNAL_NAME>#<CRC>#<FMT>#<SIZ>[#<PAL_CRC>][_all|_ciByRGBA|_allciByRGBA|_rgb|_a].{png,dds}`.
///
/// Returns `None` if the filename does not match the Rice naming grammar.
pub fn parse_rice_texture_filename(file_name: &str) -> Option<ParsedRiceTextureName> {
    let (stem, ext) = file_name.rsplit_once('.')?;
    let format = if ext.eq_ignore_ascii_case("png") {
        TextureOverrideFormat::Png
    } else if ext.eq_ignore_ascii_case("dds") {
        TextureOverrideFormat::Dds
    } else {
        return None;
    };

    // Match suffix case-insensitively (longest suffixes first).
    let stem_lower = stem.to_ascii_lowercase();
    let (base, variant) = if stem_lower.ends_with("_allcibyrgba") {
        (&stem[..stem.len() - "_allcibyrgba".len()], RiceImageVariant::CiByRgba)
    } else if stem_lower.ends_with("_cibyrgba") {
        (&stem[..stem.len() - "_cibyrgba".len()], RiceImageVariant::CiByRgba)
    } else if stem_lower.ends_with("_all") {
        (&stem[..stem.len() - "_all".len()], RiceImageVariant::All)
    } else if stem_lower.ends_with("_rgb") {
        (&stem[..stem.len() - "_rgb".len()], RiceImageVariant::Rgb)
    } else if stem_lower.ends_with("_a") {
        (&stem[..stem.len() - "_a".len()], RiceImageVariant::Alpha)
    } else {
        (stem, RiceImageVariant::Bare)
    };

    // Parse `#`-delimited fields from the right so internal names containing `#`
    // (rare, but possible in community packs) still parse unambiguously.
    let parts: Vec<&str> = base.split('#').collect();
    if parts.len() < 4 {
        return None;
    }

    // Try 4-field Rice tuple `<CRC>#<FMT>#<SIZ>#<PAL_CRC>` first when >= 5 parts.
    if parts.len() >= 5 {
        let n = parts.len();
        if let (Some(tex_crc), Some(fmt), Some(siz), Some(pal_crc)) = (
            parse_hex_u32_exact8(parts[n - 4]),
            parse_single_digit_max(parts[n - 3], 4),
            parse_single_digit_max(parts[n - 2], 3),
            parse_hex_u32_exact8(parts[n - 1]),
        ) {
            let internal_name = parts[..n - 4].join("#");
            if !internal_name.is_empty() {
                return Some(ParsedRiceTextureName {
                    internal_name,
                    key: RiceTextureKey {
                        tex_crc,
                        fmt,
                        siz,
                        pal_crc: Some(pal_crc),
                    },
                    variant,
                    format,
                });
            }
        }
    }

    // Otherwise try 3-field Rice tuple `<CRC>#<FMT>#<SIZ>`.
    let n = parts.len();
    let tex_crc = parse_hex_u32_exact8(parts[n - 3])?;
    let fmt = parse_single_digit_max(parts[n - 2], 4)?;
    let siz = parse_single_digit_max(parts[n - 1], 3)?;
    let internal_name = parts[..n - 3].join("#");
    if internal_name.is_empty() {
        return None;
    }
    Some(ParsedRiceTextureName {
        internal_name,
        key: RiceTextureKey {
            tex_crc,
            fmt,
            siz,
            pal_crc: None,
        },
        variant,
        format,
    })
}

#[inline]
fn read_valid_tmem_byte(tmem: &TmemGpuProjection, addr: usize) -> Result<u8, TexturePackError> {
    let idx = addr & (TMEM_BYTES - 1);
    if (tmem.validity_words[idx >> 5] & (1u32 << (idx & 31))) == 0 {
        return Err(TexturePackError::InvalidTmemByte {
            address: idx as u16,
        });
    }
    Ok(tmem.bytes[idx])
}

/// Compute the clean-room Rice / GlideN64 tile CRC-32 (and CI4/CI8 palette
/// CRC-32) directly from a committed [`TmemGpuProjection`] and bound
/// [`TileBindingParams`].
///
/// Unswaps TMEM odd-row 32-bit word exchange and reconstructs split-bank RGBA32
/// bytes into logical row-major RDRAM order so the resulting CRC-32 matches
/// linear RDRAM tile data identically (`compute_rice_rdram_key`). Rejects
/// unwritten TMEM bytes loudly so partially loaded tiles never produce unstable
/// hashes.
pub fn compute_rice_tile_key(
    tmem: &TmemGpuProjection,
    tile: TileBindingParams,
) -> Result<RiceTileHash, TexturePackError> {
    let geometry = resolve_tile_geometry(tile)?;
    if tile.format > 4 || tile.pixel_size > 3 {
        return Err(TexturePackError::UnsupportedTileFormat {
            format: tile.format,
            pixel_size: tile.pixel_size,
            lut_mode: tile.lut_mode,
        });
    }
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let base_bytes = tile.tmem_word_address as usize * 8;
    let stride_bytes = tile.line_words as usize * 8;
    let is_rgba32 = tile.format == 0 && tile.pixel_size == 3;
    let is_indexed = tile.lut_mode == TLUT_MODE_RGBA16 || tile.lut_mode == TLUT_MODE_IA16;

    if is_rgba32 && (base_bytes & (TMEM_BYTES - 1)) >= TMEM_HALF {
        return Err(TexturePackError::Rgba32BaseOutsideLowHalf {
            byte_address: (base_bytes & (TMEM_BYTES - 1)) as u16,
        });
    }

    let bank_mask = if is_rgba32 || is_indexed {
        TMEM_HALF - 1
    } else {
        TMEM_BYTES - 1
    };

    let mut tex_hasher = Crc32Hasher::new();
    let row_bytes = match tile.pixel_size {
        0 => width.div_ceil(2),
        1 => width,
        2 => width * 2,
        3 => width * 4,
        _ => unreachable!(),
    };
    let mut row_buf = vec![0u8; row_bytes];

    for row in 0..height {
        let odd_xor = if (row & 1) != 0 { 4usize } else { 0usize };
        let row_linear_base = base_bytes + row * stride_bytes;

        if is_rgba32 {
            // RGBA32 stores R,G in low half and B,A at +2048 in high half.
            for col in 0..width {
                let linear = (row_linear_base + col * 2) & (TMEM_HALF - 1);
                let low_phys = (linear ^ odd_xor) & (TMEM_HALF - 1);
                let r = read_valid_tmem_byte(tmem, low_phys)?;
                let g = read_valid_tmem_byte(tmem, (low_phys + 1) & (TMEM_HALF - 1))?;
                let b = read_valid_tmem_byte(tmem, TMEM_HALF + low_phys)?;
                let a =
                    read_valid_tmem_byte(tmem, TMEM_HALF + ((low_phys + 1) & (TMEM_HALF - 1)))?;
                let dst = col * 4;
                row_buf[dst] = r;
                row_buf[dst + 1] = g;
                row_buf[dst + 2] = b;
                row_buf[dst + 3] = a;
            }
        } else {
            for (i, dst) in row_buf.iter_mut().enumerate() {
                let linear = (row_linear_base + i) & bank_mask;
                let phys = (linear ^ odd_xor) & bank_mask;
                *dst = read_valid_tmem_byte(tmem, phys)?;
            }
            // Clear unused low nibble on odd-width 4-bit rows so trailing
            // padding never perturbs the tile CRC.
            if tile.pixel_size == 0 && (width & 1) != 0 {
                if let Some(last) = row_buf.last_mut() {
                    *last &= 0xF0;
                }
            }
        }
        tex_hasher.update(&row_buf);
    }

    let tex_crc = tex_hasher.finalize();

    // Compute canonical big-endian 16-bit TLUT palette CRC-32 for CI4 / CI8.
    let pal_crc = if tile.format == 2 && is_indexed {
        match tile.pixel_size {
            0 => {
                // CI4: 16 entries (32 bytes) in the tile's palette bank.
                let mut pal_hasher = Crc32Hasher::new();
                let bank_start = ((tile.palette & 0x0F) as usize) * 16;
                for i in 0..16 {
                    let addr = TMEM_HALF + (bank_start + i) * 8;
                    let hi = read_valid_tmem_byte(tmem, addr)?;
                    let lo = read_valid_tmem_byte(tmem, addr + 1)?;
                    pal_hasher.update(&[hi, lo]);
                }
                Some(pal_hasher.finalize())
            }
            1 => {
                // CI8: 256 entries (512 bytes) across high-half TMEM.
                let mut pal_hasher = Crc32Hasher::new();
                for i in 0..256 {
                    let addr = TMEM_HALF + i * 8;
                    let hi = read_valid_tmem_byte(tmem, addr)?;
                    let lo = read_valid_tmem_byte(tmem, addr + 1)?;
                    pal_hasher.update(&[hi, lo]);
                }
                Some(pal_hasher.finalize())
            }
            _ => None,
        }
    } else {
        None
    };

    let primary = RiceTextureKey {
        tex_crc,
        fmt: tile.format as u8,
        siz: tile.pixel_size as u8,
        pal_crc,
    };
    let fallback_no_pal = pal_crc.map(|_| primary.without_palette());
    Ok(RiceTileHash {
        primary,
        fallback_no_pal,
        geometry,
    })
}

/// Linear RDRAM parity helper matching [`compute_rice_tile_key`].
#[allow(clippy::too_many_arguments)]
pub fn compute_rice_rdram_key(
    rdram_bytes: &[u8],
    format: ImageFormat,
    size: PixelSize,
    width: u32,
    height: u32,
    row_stride_bytes: usize,
    tlut: Option<(TextureLutMode, &[u16])>,
    ci4_palette: u8,
) -> Result<RiceTextureKey, TexturePackError> {
    if width == 0 || height == 0 {
        return Err(TexturePackError::InvalidDimensions { width, height });
    }
    let fmt = match format {
        ImageFormat::Rgba => 0u8,
        ImageFormat::Yuv => 1u8,
        ImageFormat::ColorIndex => 2u8,
        ImageFormat::IntensityAlpha => 3u8,
        ImageFormat::Intensity => 4u8,
        _ => {
            return Err(TexturePackError::UnsupportedTileFormat {
                format: 7,
                pixel_size: 0,
                lut_mode: 0,
            })
        }
    };
    let siz = match size {
        PixelSize::Bits4 => 0u8,
        PixelSize::Bits8 => 1u8,
        PixelSize::Bits16 => 2u8,
        PixelSize::Bits32 => 3u8,
    };
    let row_bytes = match size {
        PixelSize::Bits4 => (width as usize).div_ceil(2),
        PixelSize::Bits8 => width as usize,
        PixelSize::Bits16 => width as usize * 2,
        PixelSize::Bits32 => width as usize * 4,
    };
    if row_stride_bytes < row_bytes {
        return Err(TexturePackError::PixelBufferLengthMismatch {
            expected: row_bytes,
            actual: row_stride_bytes,
        });
    }
    let required = row_stride_bytes
        .checked_mul(height as usize)
        .ok_or(TexturePackError::InvalidDimensions { width, height })?;
    if rdram_bytes.len() < required {
        return Err(TexturePackError::PixelBufferLengthMismatch {
            expected: required,
            actual: rdram_bytes.len(),
        });
    }

    let mut tex_hasher = Crc32Hasher::new();
    let mut scratch = vec![0u8; row_bytes];
    for row in 0..height as usize {
        let src = &rdram_bytes[row * row_stride_bytes..row * row_stride_bytes + row_bytes];
        scratch.copy_from_slice(src);
        if size == PixelSize::Bits4 && (width & 1) != 0 {
            if let Some(last) = scratch.last_mut() {
                *last &= 0xF0;
            }
        }
        tex_hasher.update(&scratch);
    }
    let tex_crc = tex_hasher.finalize();

    let pal_crc = if format == ImageFormat::ColorIndex {
        if let Some((mode, entries)) = tlut {
            if mode != TextureLutMode::Disabled {
                let mut pal_hasher = Crc32Hasher::new();
                match size {
                    PixelSize::Bits4 => {
                        let start = usize::from(ci4_palette & 0x0F) * 16;
                        let end = start + 16;
                        let slice = entries.get(start..end).ok_or(
                            TexturePackError::PixelBufferLengthMismatch {
                                expected: end,
                                actual: entries.len(),
                            },
                        )?;
                        for &entry in slice {
                            pal_hasher.update(&entry.to_be_bytes());
                        }
                        Some(pal_hasher.finalize())
                    }
                    PixelSize::Bits8 => {
                        let slice = entries.get(0..256).ok_or(
                            TexturePackError::PixelBufferLengthMismatch {
                                expected: 256,
                                actual: entries.len(),
                            },
                        )?;
                        for &entry in slice {
                            pal_hasher.update(&entry.to_be_bytes());
                        }
                        Some(pal_hasher.finalize())
                    }
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    Ok(RiceTextureKey {
        tex_crc,
        fmt,
        siz,
        pal_crc,
    })
}

/// Merge a paired Rice `_rgb` image and `_a` alpha-plane image into a single
/// RGBA8888 [`DecodedTexture`].
///
/// RGB channels come directly from `rgb`; alpha comes from the Rec.601 luma of
/// `alpha`'s RGB channels (identical to `r` whenever `alpha` is grayscale).
pub fn merge_rice_rgb_and_alpha(
    rgb: DecodedTexture,
    alpha: DecodedTexture,
) -> Result<DecodedTexture, TexturePackError> {
    if rgb.width() != alpha.width() || rgb.height() != alpha.height() {
        return Err(TexturePackError::RiceCodec(format!(
            "paired _rgb ({}x{}) and _a ({}x{}) dimensions do not match",
            rgb.width(),
            rgb.height(),
            alpha.width(),
            alpha.height()
        )));
    }
    let width = rgb.width();
    let height = rgb.height();
    let rgb_px = rgb.rgba8();
    let alpha_px = alpha.rgba8();
    let mut out = Vec::with_capacity(rgb_px.len());
    for (c, a) in rgb_px.chunks_exact(4).zip(alpha_px.chunks_exact(4)) {
        let luma = ((u16::from(a[0]) * 77 + u16::from(a[1]) * 150 + u16::from(a[2]) * 29 + 128)
            >> 8) as u8;
        out.extend_from_slice(&[c[0], c[1], c[2], luma]);
    }
    DecodedTexture::try_new(width, height, out)
}

/// Convert an unpaired `_rgb` Rice image to opaque RGBA8 (`alpha = 255`).
pub fn rice_rgb_only_to_rgba(rgb: DecodedTexture) -> DecodedTexture {
    let width = rgb.width();
    let height = rgb.height();
    let mut out = rgb.rgba8().to_vec();
    for px in out.chunks_exact_mut(4) {
        px[3] = 255;
    }
    DecodedTexture::try_new(width, height, out).expect("dimensions unchanged")
}

/// Convert an unpaired `_a` Rice image to white RGBA8 with luma in alpha.
pub fn rice_alpha_only_to_rgba(alpha: DecodedTexture) -> DecodedTexture {
    let width = alpha.width();
    let height = alpha.height();
    let mut out = Vec::with_capacity(alpha.rgba8().len());
    for a in alpha.rgba8().chunks_exact(4) {
        let luma = ((u16::from(a[0]) * 77 + u16::from(a[1]) * 150 + u16::from(a[2]) * 29 + 128)
            >> 8) as u8;
        out.extend_from_slice(&[255, 255, 255, luma]);
    }
    DecodedTexture::try_new(width, height, out).expect("dimensions unchanged")
}
