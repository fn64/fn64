//! Canonical TMEM and RDRAM texture decoding into RGBA8888 for deterministic
//! content hashing, HD texture override lookup, and async texture dumping.
//!
//! TMEM tile decoding delegates directly to `crate::tmem::PreparedTexelReader`
//! (the renderer's own physical TMEM reader) so odd-row XOR4, RGBA32 split
//! banks, low-half checks, preflight rules, and TLUT lookup are guaranteed
//! byte-for-byte identical with a single source of truth.

use crate::state::{ImageFormat, PixelSize, TextureLutMode};
use crate::tmem::{
    decode_direct_texel, decode_tlut_entry, resolve_indexed_texel, AddressedTmemTexel, Ci4Palette,
    PhysicalTexelReadError, PreparedTexelReader, RawTexel, ResolvedIndexedTexel, TileAddressMode,
    TileBindingParams, TileDescriptor, TmemFirstRowParity, TmemGpuProjection, TmemWordAddress,
    TLUT_MODE_DISABLED, TLUT_MODE_IA16, TLUT_MODE_RGBA16,
};

use super::{DecodedTexture, TexturePackError};

/// Maximum addressable N64 tile dimension along either axis (10-bit S10.2 /
/// `mask <= 10` per SGI N64 Programming Manual §13.7).
pub const MAX_N64_TILE_DIM: u32 = 1024;

/// Resolved N64 tile geometry for HD texture coordinate mapping and decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResolvedTileGeometry {
    /// Width of the decoded tile image in native N64 texels.
    pub width: u32,
    /// Height of the decoded tile image in native N64 texels.
    pub height: u32,
    /// Clamped span width when `mode_s_clamp != 0 || mask_s == 0`, else 0.
    pub clamp_width: u32,
    /// Clamped span height when `mode_t_clamp != 0 || mask_t == 0`, else 0.
    pub clamp_height: u32,
}

fn resolve_axis_extent(
    low_raw: u32,
    high_raw: u32,
    clamp_bit: bool,
    mask: u32,
) -> Result<(u32, u32), TexturePackError> {
    let clamps = mask == 0 || clamp_bit;
    let clamp_dim = if clamps {
        let low_int = low_raw >> 2;
        let high_int = high_raw >> 2;
        if high_int < low_int {
            return Err(TexturePackError::ReversedTileExtent { low_raw, high_raw });
        }
        high_int - low_int + 1
    } else {
        0
    };
    if mask == 0 {
        if clamp_dim == 0 || clamp_dim > MAX_N64_TILE_DIM {
            return Err(TexturePackError::InvalidDimensions {
                width: clamp_dim,
                height: clamp_dim,
            });
        }
        return Ok((clamp_dim, clamp_dim));
    }
    let mask_dim = 1u32 << mask.min(10);
    let dim = if clamps {
        clamp_dim.min(mask_dim)
    } else {
        mask_dim
    };
    if dim == 0 || dim > MAX_N64_TILE_DIM {
        return Err(TexturePackError::InvalidDimensions {
            width: dim,
            height: dim,
        });
    }
    Ok((dim, clamp_dim))
}

/// Resolve the exact addressable `(width, height)` and clamp extents of a bound
/// tile, matching `tmem_sample.wgsl::address_axis_texel`.
pub fn resolve_tile_geometry(
    tile: TileBindingParams,
) -> Result<ResolvedTileGeometry, TexturePackError> {
    if tile.bound == 0 {
        return Err(TexturePackError::UnboundTile);
    }
    let (width, clamp_width) =
        resolve_axis_extent(tile.low_s, tile.high_s, tile.mode_s_clamp != 0, tile.mask_s)?;
    let (height, clamp_height) =
        resolve_axis_extent(tile.low_t, tile.high_t, tile.mode_t_clamp != 0, tile.mask_t)?;
    Ok(ResolvedTileGeometry {
        width,
        height,
        clamp_width,
        clamp_height,
    })
}

fn decode_image_format(code: u32) -> Result<ImageFormat, TexturePackError> {
    match code {
        0 => Ok(ImageFormat::Rgba),
        1 => Ok(ImageFormat::Yuv),
        2 => Ok(ImageFormat::ColorIndex),
        3 => Ok(ImageFormat::IntensityAlpha),
        4 => Ok(ImageFormat::Intensity),
        other => Err(TexturePackError::UnsupportedTileFormat {
            format: other,
            pixel_size: 0,
            lut_mode: 0,
        }),
    }
}

fn decode_pixel_size(code: u32) -> Result<PixelSize, TexturePackError> {
    match code {
        0 => Ok(PixelSize::Bits4),
        1 => Ok(PixelSize::Bits8),
        2 => Ok(PixelSize::Bits16),
        3 => Ok(PixelSize::Bits32),
        other => Err(TexturePackError::UnsupportedTileFormat {
            format: 0,
            pixel_size: other,
            lut_mode: 0,
        }),
    }
}

fn decode_lut_mode(code: u32) -> Result<TextureLutMode, TexturePackError> {
    match code {
        TLUT_MODE_DISABLED => Ok(TextureLutMode::Disabled),
        TLUT_MODE_RGBA16 => Ok(TextureLutMode::Rgba16),
        TLUT_MODE_IA16 => Ok(TextureLutMode::Ia16),
        other => Err(TexturePackError::UnsupportedTileFormat {
            format: 0,
            pixel_size: 0,
            lut_mode: other,
        }),
    }
}

fn map_physical_read_error(
    tile: TileBindingParams,
    err: PhysicalTexelReadError,
) -> TexturePackError {
    match err {
        PhysicalTexelReadError::Rgba32BaseOutsideLowHalf { byte_address } => {
            TexturePackError::Rgba32BaseOutsideLowHalf { byte_address }
        }
        _ => TexturePackError::UnsupportedTileFormat {
            format: tile.format,
            pixel_size: tile.pixel_size,
            lut_mode: tile.lut_mode,
        },
    }
}

/// Decode every texel of a bound tile from a committed [`TmemGpuProjection`]
/// into a canonical RGBA8888 [`DecodedTexture`] via the renderer's canonical
/// [`PreparedTexelReader`].
///
/// Never hashes unwritten TMEM bytes: the first one a texel read reaches
/// returns [`TexturePackError::InvalidTmemByte`], so a partly loaded tile has
/// no hash that could change as its load completes. (The renderer reads
/// such bytes as power-on zero; this presentation-side decode neither does
/// nor counts them in the census.) An RGBA32 tile whose base address lies
/// outside low-half TMEM returns
/// [`TexturePackError::Rgba32BaseOutsideLowHalf`].
pub fn decode_tmem_tile(
    tmem: &TmemGpuProjection,
    tile: TileBindingParams,
) -> Result<(DecodedTexture, ResolvedTileGeometry), TexturePackError> {
    let geom = resolve_tile_geometry(tile)?;
    let lut_mode = decode_lut_mode(tile.lut_mode)?;
    let format = decode_image_format(tile.format)?;
    let pixel_size = decode_pixel_size(tile.pixel_size)?;

    let tmem_word = u16::try_from(tile.tmem_word_address)
        .ok()
        .and_then(|w| TmemWordAddress::try_new(w).ok())
        .ok_or(TexturePackError::UnsupportedTileFormat {
            format: tile.format,
            pixel_size: tile.pixel_size,
            lut_mode: tile.lut_mode,
        })?;
    let line_words =
        u16::try_from(tile.line_words).map_err(|_| TexturePackError::UnsupportedTileFormat {
            format: tile.format,
            pixel_size: tile.pixel_size,
            lut_mode: tile.lut_mode,
        })?;
    let palette =
        u8::try_from(tile.palette).map_err(|_| TexturePackError::UnsupportedTileFormat {
            format: tile.format,
            pixel_size: tile.pixel_size,
            lut_mode: tile.lut_mode,
        })?;
    let mode_s = TileAddressMode::from_mirror_clamp(tile.mode_s_mirror != 0, tile.mode_s_clamp != 0);
    let mode_t = TileAddressMode::from_mirror_clamp(tile.mode_t_mirror != 0, tile.mode_t_clamp != 0);
    let descriptor = TileDescriptor::from_neutral_parts(
        format,
        pixel_size,
        line_words,
        tmem_word,
        palette,
        mode_t,
        tile.mask_t as u8,
        tile.shift_t as u8,
        mode_s,
        tile.mask_s as u8,
        tile.shift_s as u8,
    );

    let prepared = PreparedTexelReader::try_new(descriptor, lut_mode)
        .map_err(|err| map_physical_read_error(tile, err))?;
    let mut reader = prepared.bind_projection(tmem);
    let mut rgba8 = Vec::with_capacity(geom.width as usize * geom.height as usize * 4);

    for row in 0..geom.height {
        for col in 0..geom.width {
            let addressed =
                AddressedTmemTexel::new(col as u16, row as u16, TmemFirstRowParity::Even);
            let decoded = reader
                .read(addressed)
                .map_err(|err| map_physical_read_error(tile, err))?;
            if let Some(address) = reader.first_unwritten() {
                return Err(TexturePackError::InvalidTmemByte { address });
            }
            rgba8.extend_from_slice(&decoded.rgba8888());
        }
    }

    let decoded = DecodedTexture::try_new(geom.width, geom.height, rgba8)?;
    Ok((decoded, geom))
}

/// Decode a linear N64 RDRAM texture buffer directly into a canonical RGBA8888
/// [`DecodedTexture`].
///
/// Authoring/parity helper: produces the exact same decoded RGBA8888 pixels and
/// [`super::TextureHash`] as loading the same texture into TMEM and decoding
/// via [`decode_tmem_tile`]. (Not currently invoked on a live offline RDRAM
/// scan path; live runtime dumping and override lookup operate on committed
/// TMEM tiles via [`decode_tmem_tile`].)
#[allow(clippy::too_many_arguments)]
pub fn decode_rdram_texture(
    rdram_bytes: &[u8],
    format: ImageFormat,
    size: PixelSize,
    width: u32,
    height: u32,
    row_stride_bytes: usize,
    tlut: Option<(TextureLutMode, &[u16])>,
    ci4_palette: u8,
) -> Result<DecodedTexture, TexturePackError> {
    if width == 0 || height == 0 || width > MAX_N64_TILE_DIM || height > MAX_N64_TILE_DIM {
        return Err(TexturePackError::InvalidDimensions { width, height });
    }
    let min_row_bytes = match size {
        PixelSize::Bits4 => (width as usize).div_ceil(2),
        PixelSize::Bits8 => width as usize,
        PixelSize::Bits16 => width as usize * 2,
        PixelSize::Bits32 => width as usize * 4,
    };
    if row_stride_bytes < min_row_bytes {
        return Err(TexturePackError::PixelBufferLengthMismatch {
            expected: min_row_bytes,
            actual: row_stride_bytes,
        });
    }
    let required_bytes = row_stride_bytes
        .checked_mul(height as usize)
        .ok_or(TexturePackError::InvalidDimensions { width, height })?;
    if rdram_bytes.len() < required_bytes {
        return Err(TexturePackError::PixelBufferLengthMismatch {
            expected: required_bytes,
            actual: rdram_bytes.len(),
        });
    }

    let palette = Ci4Palette::try_new(ci4_palette & 0x0F).expect("4-bit palette");
    let lut_mode = tlut.map_or(TextureLutMode::Disabled, |(mode, _)| mode);
    let mut rgba8 = Vec::with_capacity(width as usize * height as usize * 4);

    for row in 0..height as usize {
        let row_slice =
            &rdram_bytes[row * row_stride_bytes..row * row_stride_bytes + min_row_bytes];
        for col in 0..width as usize {
            let rgba = if lut_mode != TextureLutMode::Disabled {
                let (_, entries) = tlut.expect("tlut present when lut_mode enabled");
                let index = match size {
                    PixelSize::Bits4 => {
                        let b = row_slice[col / 2];
                        let nibble = if (col & 1) == 0 {
                            (b >> 4) & 0x0F
                        } else {
                            b & 0x0F
                        };
                        (palette.value() << 4) | nibble
                    }
                    PixelSize::Bits8 => row_slice[col],
                    PixelSize::Bits16 => row_slice[col * 2],
                    PixelSize::Bits32 => {
                        return Err(TexturePackError::UnsupportedTileFormat {
                            format: 0,
                            pixel_size: 3,
                            lut_mode: 2,
                        });
                    }
                };
                let entry = *entries.get(usize::from(index)).ok_or(
                    TexturePackError::PixelBufferLengthMismatch {
                        expected: usize::from(index) + 1,
                        actual: entries.len(),
                    },
                )?;
                let raw_idx = RawTexel::try_new(PixelSize::Bits8, u32::from(index)).unwrap();
                let resolved =
                    resolve_indexed_texel(ImageFormat::ColorIndex, raw_idx, palette, lut_mode)
                        .map_err(|_| TexturePackError::UnsupportedTileFormat {
                            format: 2,
                            pixel_size: 1,
                            lut_mode: 2,
                        })?;
                let decoded = match resolved {
                    ResolvedIndexedTexel::Tlut(lookup) => {
                        let raw_entry =
                            RawTexel::try_new(PixelSize::Bits16, u32::from(entry)).unwrap();
                        decode_tlut_entry(lookup, raw_entry).map_err(|_| {
                            TexturePackError::UnsupportedTileFormat {
                                format: 2,
                                pixel_size: 1,
                                lut_mode: 2,
                            }
                        })?
                    }
                    ResolvedIndexedTexel::Direct(d) => d,
                };
                decoded.rgba8888()
            } else if format == ImageFormat::ColorIndex {
                let raw = match size {
                    PixelSize::Bits4 => {
                        let b = row_slice[col / 2];
                        let nibble = if (col & 1) == 0 {
                            (b >> 4) & 0x0F
                        } else {
                            b & 0x0F
                        };
                        RawTexel::try_new(PixelSize::Bits4, u32::from(nibble)).unwrap()
                    }
                    PixelSize::Bits8 => {
                        RawTexel::try_new(PixelSize::Bits8, u32::from(row_slice[col])).unwrap()
                    }
                    _ => {
                        return Err(TexturePackError::UnsupportedTileFormat {
                            format: 2,
                            pixel_size: 2,
                            lut_mode: 0,
                        });
                    }
                };
                match resolve_indexed_texel(format, raw, palette, TextureLutMode::Disabled) {
                    Ok(ResolvedIndexedTexel::Direct(d)) => d.rgba8888(),
                    _ => {
                        return Err(TexturePackError::UnsupportedTileFormat {
                            format: 2,
                            pixel_size: 2,
                            lut_mode: 0,
                        });
                    }
                }
            } else {
                let raw = match size {
                    PixelSize::Bits4 => {
                        let b = row_slice[col / 2];
                        let nibble = if (col & 1) == 0 {
                            (b >> 4) & 0x0F
                        } else {
                            b & 0x0F
                        };
                        RawTexel::try_new(PixelSize::Bits4, u32::from(nibble)).unwrap()
                    }
                    PixelSize::Bits8 => {
                        RawTexel::try_new(PixelSize::Bits8, u32::from(row_slice[col])).unwrap()
                    }
                    PixelSize::Bits16 => RawTexel::try_new(
                        PixelSize::Bits16,
                        u32::from(u16::from_be_bytes([
                            row_slice[col * 2],
                            row_slice[col * 2 + 1],
                        ])),
                    )
                    .unwrap(),
                    PixelSize::Bits32 => RawTexel::try_new(
                        PixelSize::Bits32,
                        u32::from_be_bytes([
                            row_slice[col * 4],
                            row_slice[col * 4 + 1],
                            row_slice[col * 4 + 2],
                            row_slice[col * 4 + 3],
                        ]),
                    )
                    .unwrap(),
                };
                decode_direct_texel(format, raw)
                    .map_err(|_| TexturePackError::UnsupportedTileFormat {
                        format: 0,
                        pixel_size: 0,
                        lut_mode: 0,
                    })?
                    .rgba8888()
            };
            rgba8.extend_from_slice(&rgba);
        }
    }

    DecodedTexture::try_new(width, height, rgba8)
}
