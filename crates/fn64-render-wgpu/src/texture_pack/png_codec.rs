//! Clean-room PNG encoder and decoder for Presentation-only texture packs and
//! async texture dumps (W3C Portable Network Graphics Specification, 2nd Ed.).
//!
//! Uses only `flate2` (pure-Rust DEFLATE/zlib) and `crc32fast`, both already in
//! the workspace lockfile. Rejects malformed chunks, bad CRCs, interlaced PNGs,
//! oversized dimensions, and zip-bomb IDAT streams loudly.

use std::io::{Read, Write};

use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};

use super::{DecodedTexture, TexturePackError, MAX_OVERRIDE_TEXTURE_DIM};

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Hard ceiling on raw decompressed scanline bytes (4096 × 4096 × 8 bytes/px
/// for 16-bit RGBA + 1 filter byte per row ≈ 128 MiB + 4 KiB).
const MAX_DECOMPRESSED_SCANLINE_BYTES: u64 =
    (MAX_OVERRIDE_TEXTURE_DIM as u64) * (MAX_OVERRIDE_TEXTURE_DIM as u64) * 8
        + (MAX_OVERRIDE_TEXTURE_DIM as u64);

fn write_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(tag);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
}

/// Encode tightly packed RGBA8888 pixels as a standard non-interlaced 8-bit
/// RGBA PNG with zlib compression.
pub fn encode_rgba8_png(
    width: u32,
    height: u32,
    rgba8: &[u8],
) -> Result<Vec<u8>, TexturePackError> {
    if width == 0 || height == 0 {
        return Err(TexturePackError::InvalidDimensions { width, height });
    }
    if width > MAX_OVERRIDE_TEXTURE_DIM || height > MAX_OVERRIDE_TEXTURE_DIM {
        return Err(TexturePackError::DimensionsExceedLimit {
            width,
            height,
            max_dim: MAX_OVERRIDE_TEXTURE_DIM,
        });
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(TexturePackError::InvalidDimensions { width, height })?;
    if rgba8.len() != expected {
        return Err(TexturePackError::PixelBufferLengthMismatch {
            expected,
            actual: rgba8.len(),
        });
    }

    let stride = width as usize * 4;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    for row in 0..height as usize {
        encoder
            .write_all(&[0u8])
            .map_err(|e| TexturePackError::PngCodec(format!("zlib write filter byte: {e}")))?;
        encoder
            .write_all(&rgba8[row * stride..(row + 1) * stride])
            .map_err(|e| TexturePackError::PngCodec(format!("zlib write scanline: {e}")))?;
    }
    let compressed = encoder
        .finish()
        .map_err(|e| TexturePackError::PngCodec(format!("zlib finish: {e}")))?;

    let mut out = Vec::with_capacity(64 + compressed.len());
    out.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type: RGBA
    ihdr[10] = 0; // compression: deflate
    ihdr[11] = 0; // filter: adaptive
    ihdr[12] = 0; // interlace: none
    write_chunk(&mut out, b"IHDR", &ihdr);
    write_chunk(&mut out, b"IDAT", &compressed);
    write_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Decode a PNG image into tightly packed RGBA8888 pixels.
///
/// Supports non-interlaced PNG color types 0 (grayscale), 2 (RGB), 3 (indexed
/// `PLTE`), 4 (grayscale+alpha), and 6 (RGBA) with all five standard PNG
/// scanline filters (`None`, `Sub`, `Up`, `Average`, `Paeth`) and `tRNS`
/// transparency chunks.
pub fn decode_png(bytes: &[u8]) -> Result<DecodedTexture, TexturePackError> {
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..8] != PNG_SIGNATURE {
        return Err(TexturePackError::PngCodec(
            "missing or invalid PNG signature".into(),
        ));
    }

    let mut pos = 8usize;
    let mut ihdr: Option<Ihdr> = None;
    let mut palette: Option<Vec<[u8; 3]>> = None;
    let mut trns: Option<Vec<u8>> = None;
    let mut idat = Vec::new();
    let mut saw_iend = false;

    while pos < bytes.len() {
        if pos + 12 > bytes.len() {
            return Err(TexturePackError::PngCodec(
                "truncated PNG chunk header".into(),
            ));
        }
        let chunk_len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let tag: [u8; 4] = bytes[pos + 4..pos + 8].try_into().unwrap();
        let data_start = pos + 8;
        let data_end = data_start
            .checked_add(chunk_len)
            .ok_or_else(|| TexturePackError::PngCodec("PNG chunk length overflow".into()))?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or_else(|| TexturePackError::PngCodec("PNG chunk CRC overflow".into()))?;
        if crc_end > bytes.len() {
            return Err(TexturePackError::PngCodec(format!(
                "truncated PNG chunk {:?}",
                std::str::from_utf8(&tag).unwrap_or("????")
            )));
        }
        let stored_crc = u32::from_be_bytes(bytes[data_end..crc_end].try_into().unwrap());
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&bytes[pos + 4..data_end]);
        let computed_crc = hasher.finalize();
        if stored_crc != computed_crc {
            return Err(TexturePackError::PngCodec(format!(
                "CRC mismatch in PNG chunk {:?} (stored {stored_crc:#010x}, computed {computed_crc:#010x})",
                std::str::from_utf8(&tag).unwrap_or("????")
            )));
        }
        let data = &bytes[data_start..data_end];
        pos = crc_end;

        match &tag {
            b"IHDR" => {
                if ihdr.is_some() {
                    return Err(TexturePackError::PngCodec("duplicate IHDR chunk".into()));
                }
                ihdr = Some(parse_ihdr(data)?);
            }
            b"PLTE" => {
                if ihdr.is_none() {
                    return Err(TexturePackError::PngCodec("PLTE before IHDR".into()));
                }
                if data.is_empty() || !data.len().is_multiple_of(3) || data.len() > 256 * 3 {
                    return Err(TexturePackError::PngCodec(format!(
                        "invalid PLTE length {}",
                        data.len()
                    )));
                }
                palette = Some(
                    data.chunks_exact(3)
                        .map(|c| [c[0], c[1], c[2]])
                        .collect::<Vec<_>>(),
                );
            }
            b"tRNS" => {
                if ihdr.is_none() {
                    return Err(TexturePackError::PngCodec("tRNS before IHDR".into()));
                }
                trns = Some(data.to_vec());
            }
            b"IDAT" => {
                if ihdr.is_none() {
                    return Err(TexturePackError::PngCodec("IDAT before IHDR".into()));
                }
                idat.extend_from_slice(data);
            }
            b"IEND" => {
                if !data.is_empty() {
                    return Err(TexturePackError::PngCodec("non-empty IEND chunk".into()));
                }
                saw_iend = true;
                break;
            }
            _ => {
                if ihdr.is_none() {
                    return Err(TexturePackError::PngCodec(
                        "chunk appeared before IHDR".into(),
                    ));
                }
                // Ancillary chunks (sRGB, gAMA, pHYs, tEXt, etc.) have bit 5 of
                // tag[0] set; unknown critical chunks must fail loudly.
                if (tag[0] & 0x20) == 0 {
                    return Err(TexturePackError::PngCodec(format!(
                        "unsupported critical PNG chunk {:?}",
                        std::str::from_utf8(&tag).unwrap_or("????")
                    )));
                }
            }
        }
    }

    if !saw_iend {
        return Err(TexturePackError::PngCodec("missing IEND chunk".into()));
    }
    let ihdr = ihdr.ok_or_else(|| TexturePackError::PngCodec("missing IHDR chunk".into()))?;
    if idat.is_empty() {
        return Err(TexturePackError::PngCodec("missing IDAT chunk".into()));
    }

    let raw_row_bytes = ihdr.raw_row_bytes()?;
    let expected_raw_len = (raw_row_bytes as u64 + 1)
        .checked_mul(ihdr.height as u64)
        .ok_or_else(|| TexturePackError::PngCodec("scanline size overflow".into()))?;
    if expected_raw_len > MAX_DECOMPRESSED_SCANLINE_BYTES {
        return Err(TexturePackError::PngCodec(format!(
            "decompressed scanlines ({expected_raw_len} bytes) exceed safety limit"
        )));
    }

    let mut decoder = ZlibDecoder::new(idat.as_slice()).take(expected_raw_len + 1);
    let mut raw = Vec::with_capacity(expected_raw_len as usize);
    decoder
        .read_to_end(&mut raw)
        .map_err(|e| TexturePackError::PngCodec(format!("IDAT zlib decompression failed: {e}")))?;
    if raw.len() as u64 != expected_raw_len {
        return Err(TexturePackError::PngCodec(format!(
            "IDAT decompressed length {} does not match expected {}",
            raw.len(),
            expected_raw_len
        )));
    }

    let bpp = ihdr.filter_bpp();
    let mut prev_row = vec![0u8; raw_row_bytes];
    let mut cur_row = vec![0u8; raw_row_bytes];
    let mut rgba8 = vec![0u8; ihdr.width as usize * ihdr.height as usize * 4];

    for y in 0..ihdr.height as usize {
        let src_start = y * (raw_row_bytes + 1);
        let filter = raw[src_start];
        let src = &raw[src_start + 1..src_start + 1 + raw_row_bytes];
        unfilter_scanline(filter, src, &prev_row, &mut cur_row, bpp)?;
        expand_row_to_rgba8(
            &ihdr,
            &cur_row,
            palette.as_deref(),
            trns.as_deref(),
            &mut rgba8[y * ihdr.width as usize * 4..(y + 1) * ihdr.width as usize * 4],
        )?;
        std::mem::swap(&mut prev_row, &mut cur_row);
    }

    DecodedTexture::try_new(ihdr.width, ihdr.height, rgba8)
}

#[derive(Clone, Copy, Debug)]
struct Ihdr {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
}

impl Ihdr {
    fn channels(self) -> usize {
        match self.color_type {
            0 => 1, // Grayscale
            2 => 3, // RGB
            3 => 1, // Indexed
            4 => 2, // Grayscale + Alpha
            6 => 4, // RGBA
            _ => unreachable!("validated in parse_ihdr"),
        }
    }

    fn raw_row_bytes(self) -> Result<usize, TexturePackError> {
        let bits_per_pixel = self.channels() * self.bit_depth as usize;
        let row_bits = (self.width as usize)
            .checked_mul(bits_per_pixel)
            .ok_or_else(|| TexturePackError::PngCodec("row bit width overflow".into()))?;
        Ok(row_bits.div_ceil(8))
    }

    fn filter_bpp(self) -> usize {
        (self.channels() * self.bit_depth as usize)
            .div_ceil(8)
            .max(1)
    }
}

fn parse_ihdr(data: &[u8]) -> Result<Ihdr, TexturePackError> {
    if data.len() != 13 {
        return Err(TexturePackError::PngCodec(format!(
            "IHDR must be 13 bytes, got {}",
            data.len()
        )));
    }
    let width = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let height = u32::from_be_bytes(data[4..8].try_into().unwrap());
    let bit_depth = data[8];
    let color_type = data[9];
    let compression = data[10];
    let filter = data[11];
    let interlace = data[12];

    if width == 0 || height == 0 {
        return Err(TexturePackError::InvalidDimensions { width, height });
    }
    if width > MAX_OVERRIDE_TEXTURE_DIM || height > MAX_OVERRIDE_TEXTURE_DIM {
        return Err(TexturePackError::DimensionsExceedLimit {
            width,
            height,
            max_dim: MAX_OVERRIDE_TEXTURE_DIM,
        });
    }
    if compression != 0 || filter != 0 {
        return Err(TexturePackError::PngCodec(format!(
            "unsupported PNG compression={compression} filter={filter}"
        )));
    }
    if interlace != 0 {
        return Err(TexturePackError::PngCodec(
            "interlaced (Adam7) PNGs are not supported; re-export as non-interlaced PNG".into(),
        ));
    }
    let legal = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if !legal {
        return Err(TexturePackError::PngCodec(format!(
            "unsupported PNG color_type={color_type} bit_depth={bit_depth}"
        )));
    }
    Ok(Ihdr {
        width,
        height,
        bit_depth,
        color_type,
    })
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a_i = i32::from(a);
    let b_i = i32::from(b);
    let c_i = i32::from(c);
    let p = a_i + b_i - c_i;
    let pa = (p - a_i).abs();
    let pb = (p - b_i).abs();
    let pc = (p - c_i).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn unfilter_scanline(
    filter: u8,
    src: &[u8],
    prev: &[u8],
    dst: &mut [u8],
    bpp: usize,
) -> Result<(), TexturePackError> {
    match filter {
        0 => dst.copy_from_slice(src),
        1 => {
            for i in 0..src.len() {
                let left = if i >= bpp { dst[i - bpp] } else { 0 };
                dst[i] = src[i].wrapping_add(left);
            }
        }
        2 => {
            for i in 0..src.len() {
                dst[i] = src[i].wrapping_add(prev[i]);
            }
        }
        3 => {
            for i in 0..src.len() {
                let left = if i >= bpp { u16::from(dst[i - bpp]) } else { 0 };
                let up = u16::from(prev[i]);
                dst[i] = src[i].wrapping_add(((left + up) >> 1) as u8);
            }
        }
        4 => {
            for i in 0..src.len() {
                let left = if i >= bpp { dst[i - bpp] } else { 0 };
                let up = prev[i];
                let up_left = if i >= bpp { prev[i - bpp] } else { 0 };
                dst[i] = src[i].wrapping_add(paeth_predictor(left, up, up_left));
            }
        }
        other => {
            return Err(TexturePackError::PngCodec(format!(
                "invalid PNG scanline filter type {other}"
            )));
        }
    }
    Ok(())
}

fn read_sub_byte_sample(row: &[u8], x: usize, bit_depth: u8) -> u8 {
    let bits_per_sample = bit_depth as usize;
    let samples_per_byte = 8 / bits_per_sample;
    let byte = row[x / samples_per_byte];
    let shift = 8 - bits_per_sample * ((x % samples_per_byte) + 1);
    let mask = ((1u16 << bits_per_sample) - 1) as u8;
    (byte >> shift) & mask
}

fn expand_gray_to_u8(sample: u8, bit_depth: u8) -> u8 {
    match bit_depth {
        1 => {
            if sample != 0 {
                0xFF
            } else {
                0x00
            }
        }
        2 => sample * 0x55,
        4 => (sample << 4) | sample,
        8 => sample,
        _ => unreachable!(),
    }
}

fn expand_row_to_rgba8(
    ihdr: &Ihdr,
    row: &[u8],
    palette: Option<&[[u8; 3]]>,
    trns: Option<&[u8]>,
    out_rgba: &mut [u8],
) -> Result<(), TexturePackError> {
    let width = ihdr.width as usize;
    match (ihdr.color_type, ihdr.bit_depth) {
        (6, 8) => out_rgba.copy_from_slice(row),
        (6, 16) => {
            for (dst, src) in out_rgba.chunks_exact_mut(4).zip(row.chunks_exact(8)) {
                dst[0] = src[0];
                dst[1] = src[2];
                dst[2] = src[4];
                dst[3] = src[6];
            }
        }
        (2, 8) => {
            let key = trns.filter(|t| t.len() == 6).map(|t| [t[1], t[3], t[5]]);
            for (dst, src) in out_rgba.chunks_exact_mut(4).zip(row.chunks_exact(3)) {
                let rgb = [src[0], src[1], src[2]];
                dst[0..3].copy_from_slice(&rgb);
                dst[3] = if key == Some(rgb) { 0 } else { 0xFF };
            }
        }
        (2, 16) => {
            let key = trns.filter(|t| t.len() == 6).map(|t| {
                [
                    u16::from_be_bytes([t[0], t[1]]),
                    u16::from_be_bytes([t[2], t[3]]),
                    u16::from_be_bytes([t[4], t[5]]),
                ]
            });
            for (dst, src) in out_rgba.chunks_exact_mut(4).zip(row.chunks_exact(6)) {
                let rgb16 = [
                    u16::from_be_bytes([src[0], src[1]]),
                    u16::from_be_bytes([src[2], src[3]]),
                    u16::from_be_bytes([src[4], src[5]]),
                ];
                dst[0] = src[0];
                dst[1] = src[2];
                dst[2] = src[4];
                dst[3] = if key == Some(rgb16) { 0 } else { 0xFF };
            }
        }
        (4, 8) => {
            for (dst, src) in out_rgba.chunks_exact_mut(4).zip(row.chunks_exact(2)) {
                dst[0] = src[0];
                dst[1] = src[0];
                dst[2] = src[0];
                dst[3] = src[1];
            }
        }
        (4, 16) => {
            for (dst, src) in out_rgba.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                dst[0] = src[0];
                dst[1] = src[0];
                dst[2] = src[0];
                dst[3] = src[2];
            }
        }
        (0, 16) => {
            let key = trns
                .filter(|t| t.len() == 2)
                .map(|t| u16::from_be_bytes([t[0], t[1]]));
            for (dst, src) in out_rgba.chunks_exact_mut(4).zip(row.chunks_exact(2)) {
                let g16 = u16::from_be_bytes([src[0], src[1]]);
                dst[0] = src[0];
                dst[1] = src[0];
                dst[2] = src[0];
                dst[3] = if key == Some(g16) { 0 } else { 0xFF };
            }
        }
        (0, d) => {
            let key = trns
                .filter(|t| t.len() == 2)
                .map(|t| u16::from_be_bytes([t[0], t[1]]));
            for (x, dst) in out_rgba.chunks_exact_mut(4).enumerate().take(width) {
                let raw_sample = if d == 8 {
                    row[x]
                } else {
                    read_sub_byte_sample(row, x, d)
                };
                let g = expand_gray_to_u8(raw_sample, d);
                dst[0] = g;
                dst[1] = g;
                dst[2] = g;
                dst[3] = if key == Some(u16::from(raw_sample)) {
                    0
                } else {
                    0xFF
                };
            }
        }
        (3, d) => {
            let palette = palette.ok_or_else(|| {
                TexturePackError::PngCodec("indexed PNG missing required PLTE chunk".into())
            })?;
            for (x, dst) in out_rgba.chunks_exact_mut(4).enumerate().take(width) {
                let idx = if d == 8 {
                    row[x] as usize
                } else {
                    read_sub_byte_sample(row, x, d) as usize
                };
                let rgb = *palette.get(idx).ok_or_else(|| {
                    TexturePackError::PngCodec(format!(
                        "palette index {idx} out of bounds for PLTE length {}",
                        palette.len()
                    ))
                })?;
                let alpha = trns.and_then(|t| t.get(idx).copied()).unwrap_or(0xFF);
                dst[0] = rgb[0];
                dst[1] = rgb[1];
                dst[2] = rgb[2];
                dst[3] = alpha;
            }
        }
        _ => unreachable!("validated in parse_ihdr"),
    }
    Ok(())
}
