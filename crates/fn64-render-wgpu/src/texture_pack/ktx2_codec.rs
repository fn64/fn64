//! Clean-room Khronos KTX2 (v2.0) decoder and authoring encoder for
//! Presentation-only HD texture overrides.
//!
//! Specification: Khronos *KTX File Format Specification* v2.0 and
//! *Khronos Data Format Specification* v1.3.
//! Supports 2D non-array textures with full mipmap chains in:
//! - `VK_FORMAT_R8G8B8A8_UNORM` (37)
//! - `VK_FORMAT_R8G8B8A8_SRGB` (43)
//! - `VK_FORMAT_B8G8R8A8_UNORM` (44, swizzled to RGBA8)
//! - `VK_FORMAT_B8G8R8A8_SRGB` (50, swizzled to RGBA8)
//! with `supercompressionScheme = 0` (None) or `3` (ZLIB via `flate2`).
//!
//! Color-space note: N64 RDP color-combiner and framebuffer arithmetic runs
//! directly in display/gamma space without hardware sRGB linearization. Both
//! `*_UNORM` and `*_SRGB` KTX2 inputs are therefore uploaded as
//! `wgpu::TextureFormat::Rgba8Unorm` with no automatic sRGB-to-linear
//! conversion so authored packs match dumped N64 PNGs 1:1.
//!
//! Unsupported Vulkan formats, BasisLZ/Zstandard supercompression, 3D/cubemap/
//! array textures, or malformed headers/level indices fail loudly with typed
//! errors.

use std::io::{Read, Write};

use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};

use super::{TextureOverrideImage, TexturePackError, MAX_OVERRIDE_TEXTURE_DIM};

const KTX2_IDENTIFIER: [u8; 12] = [
    0xAB, 0x4B, 0x54, 0x58, 0x20, 0x32, 0x30, 0xBB, 0x0D, 0x0A, 0x1A, 0x0A,
];
const KTX2_HEADER_BYTES: usize = 80;
const KTX2_LEVEL_INDEX_ENTRY_BYTES: usize = 24;

pub const VK_FORMAT_R8G8B8A8_UNORM: u32 = 37;
pub const VK_FORMAT_R8G8B8A8_SRGB: u32 = 43;
pub const VK_FORMAT_B8G8R8A8_UNORM: u32 = 44;
pub const VK_FORMAT_B8G8R8A8_SRGB: u32 = 50;

const KTX2_SUPERCOMPRESSION_NONE: u32 = 0;
const KTX2_SUPERCOMPRESSION_ZLIB: u32 = 3;

/// Size in bytes of the Khronos Data Format Specification v1.3 Basic DFD for
/// 4-channel `VK_FORMAT_R8G8B8A8_UNORM` (4B totalSize + 24B block header +
/// 4 * 16B channel sample descriptors).
pub(crate) const KTX2_RGBA8_UNORM_DFD_BYTES: usize = 92;

fn build_rgba8_unorm_dfd() -> [u8; KTX2_RGBA8_UNORM_DFD_BYTES] {
    let mut dfd = [0u8; KTX2_RGBA8_UNORM_DFD_BYTES];
    let mut cursor = 0usize;
    let mut push_u32 = |v: u32| {
        dfd[cursor..cursor + 4].copy_from_slice(&v.to_le_bytes());
        cursor += 4;
    };
    // dfdTotalSize = 92 bytes
    push_u32(KTX2_RGBA8_UNORM_DFD_BYTES as u32);
    // Basic DFD header (24 bytes):
    // word 0: vendorId = 0 (Khronos), descriptorType = 0 (BASICFORMAT)
    push_u32(0);
    // word 1: versionNumber = 2 (DFD v1.3), descriptorBlockSize = 88
    push_u32((88u32 << 16) | 2u32);
    // word 2: colorModel = RGBSDA (1), colorPrimaries = BT709/sRGB (1),
    // transferFunction = LINEAR (1), flags = ALPHA_STRAIGHT (0)
    push_u32(1u32 | (1u32 << 8) | (1u32 << 16));
    // word 3: texelBlockDimension0..3 = 1x1x1x1 (stored minus 1 => 0)
    push_u32(0);
    // word 4: bytesPlane0 = 4 (32-bit RGBA8 texel), bytesPlane1..3 = 0
    push_u32(4);
    // word 5: bytesPlane4..7 = 0
    push_u32(0);
    // 4 sample descriptors: R(0), G(1), B(2), A(15), each 8-bit unsigned [0..255]
    for (bit_offset, channel_id) in [(0u32, 0u32), (8, 1), (16, 2), (24, 15)] {
        // bitOffset (0..15) | bitLength-1 = 7 (16..23) | channelType (24..31)
        push_u32(bit_offset | (7u32 << 16) | (channel_id << 24));
        push_u32(0); // samplePosition0..3
        push_u32(0); // sampleLower
        push_u32(255); // sampleUpper
    }
    debug_assert_eq!(cursor, KTX2_RGBA8_UNORM_DFD_BYTES);
    dfd
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// Decode a KTX2 2D texture (and optional mipmap chain) into RGBA8 mip levels
/// suitable for direct upload to `wgpu::TextureFormat::Rgba8Unorm`.
pub fn decode_ktx2(bytes: &[u8]) -> Result<TextureOverrideImage, TexturePackError> {
    if bytes.len() < KTX2_HEADER_BYTES || bytes[..12] != KTX2_IDENTIFIER {
        return Err(TexturePackError::Ktx2Codec(
            "missing or invalid KTX2 identifier/header".into(),
        ));
    }

    let vk_format = read_u32_le(bytes, 12);
    let _type_size = read_u32_le(bytes, 16);
    let width = read_u32_le(bytes, 20);
    let height = read_u32_le(bytes, 24);
    let depth = read_u32_le(bytes, 28);
    let layer_count = read_u32_le(bytes, 32);
    let face_count = read_u32_le(bytes, 36);
    let raw_level_count = read_u32_le(bytes, 40);
    let supercompression = read_u32_le(bytes, 44);

    let swizzle_bgra = match vk_format {
        VK_FORMAT_R8G8B8A8_UNORM | VK_FORMAT_R8G8B8A8_SRGB => false,
        VK_FORMAT_B8G8R8A8_UNORM | VK_FORMAT_B8G8R8A8_SRGB => true,
        other => {
            return Err(TexturePackError::Ktx2Codec(format!(
                "unsupported KTX2 vkFormat {other} (supported: RGBA8/BGRA8 UNORM/SRGB)"
            )));
        }
    };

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
    if depth != 0 {
        return Err(TexturePackError::Ktx2Codec(format!(
            "3D KTX2 textures (pixelDepth={depth}) are not supported"
        )));
    }
    if layer_count > 1 {
        return Err(TexturePackError::Ktx2Codec(format!(
            "array KTX2 textures (layerCount={layer_count}) are not supported"
        )));
    }
    if face_count != 1 {
        return Err(TexturePackError::Ktx2Codec(format!(
            "cubemap KTX2 textures (faceCount={face_count}) are not supported"
        )));
    }
    if !matches!(
        supercompression,
        KTX2_SUPERCOMPRESSION_NONE | KTX2_SUPERCOMPRESSION_ZLIB
    ) {
        return Err(TexturePackError::Ktx2Codec(format!(
            "unsupported KTX2 supercompressionScheme {supercompression} (supported: 0=None, 3=ZLIB)"
        )));
    }

    let level_count = raw_level_count.max(1);
    let max_mips = 32 - width.max(height).leading_zeros();
    if level_count > max_mips {
        return Err(TexturePackError::Ktx2Codec(format!(
            "KTX2 levelCount {level_count} exceeds max mip levels {max_mips} for {width}x{height}"
        )));
    }

    let index_end = KTX2_HEADER_BYTES
        .checked_add(level_count as usize * KTX2_LEVEL_INDEX_ENTRY_BYTES)
        .ok_or_else(|| TexturePackError::Ktx2Codec("KTX2 level index overflow".into()))?;
    if index_end > bytes.len() {
        return Err(TexturePackError::Ktx2Codec(
            "truncated KTX2 level index table".into(),
        ));
    }

    let mut mip_levels = Vec::with_capacity(level_count as usize);
    for level in 0..level_count {
        let entry_off = KTX2_HEADER_BYTES + level as usize * KTX2_LEVEL_INDEX_ENTRY_BYTES;
        let byte_offset = read_u64_le(bytes, entry_off);
        let byte_length = read_u64_le(bytes, entry_off + 8);
        let uncompressed_length = read_u64_le(bytes, entry_off + 16);

        let mip_w = (width >> level).max(1);
        let mip_h = (height >> level).max(1);
        let expected_bytes = u64::from(mip_w) * u64::from(mip_h) * 4;
        if uncompressed_length != expected_bytes {
            return Err(TexturePackError::Ktx2Codec(format!(
                "KTX2 mip {level} uncompressedByteLength {uncompressed_length} != expected {expected_bytes} ({mip_w}x{mip_h} RGBA8)"
            )));
        }

        let start = usize::try_from(byte_offset)
            .map_err(|_| TexturePackError::Ktx2Codec("KTX2 level offset overflow".into()))?;
        let len = usize::try_from(byte_length)
            .map_err(|_| TexturePackError::Ktx2Codec("KTX2 level length overflow".into()))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| TexturePackError::Ktx2Codec("KTX2 level range overflow".into()))?;
        if end > bytes.len() {
            return Err(TexturePackError::Ktx2Codec(format!(
                "KTX2 mip {level} range {start}..{end} exceeds file length {}",
                bytes.len()
            )));
        }
        let payload = &bytes[start..end];

        let mut rgba = match supercompression {
            KTX2_SUPERCOMPRESSION_NONE => {
                if payload.len() as u64 != expected_bytes {
                    return Err(TexturePackError::Ktx2Codec(format!(
                        "KTX2 uncompressed mip {level} byteLength {} != expected {expected_bytes}",
                        payload.len()
                    )));
                }
                payload.to_vec()
            }
            KTX2_SUPERCOMPRESSION_ZLIB => {
                let mut decoder = ZlibDecoder::new(payload).take(expected_bytes + 1);
                let mut out = Vec::with_capacity(expected_bytes as usize);
                decoder.read_to_end(&mut out).map_err(|e| {
                    TexturePackError::Ktx2Codec(format!(
                        "KTX2 mip {level} ZLIB decompression failed: {e}"
                    ))
                })?;
                if out.len() as u64 != expected_bytes {
                    return Err(TexturePackError::Ktx2Codec(format!(
                        "KTX2 mip {level} ZLIB output {} != expected {expected_bytes}",
                        out.len()
                    )));
                }
                out
            }
            _ => unreachable!(),
        };

        if swizzle_bgra {
            for px in rgba.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        mip_levels.push(rgba);
    }

    if raw_level_count == 0 {
        let base = mip_levels.pop().expect("level_count >= 1");
        let decoded = super::DecodedTexture::try_new(width, height, base)?;
        return Ok(TextureOverrideImage::from_decoded_with_mipmaps(decoded));
    }

    TextureOverrideImage::try_new(width, height, mip_levels)
}

/// Encode RGBA8 mip levels into a spec-compliant KTX2 v2.0 container
/// (`VK_FORMAT_R8G8B8A8_UNORM`, optional ZLIB supercompression).
pub fn encode_ktx2_rgba8(
    width: u32,
    height: u32,
    mip_levels: &[&[u8]],
    zlib_compress: bool,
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
    if mip_levels.is_empty() {
        return Err(TexturePackError::Ktx2Codec(
            "KTX2 requires at least one mip level".into(),
        ));
    }
    let max_mips = 32 - width.max(height).leading_zeros();
    if mip_levels.len() as u32 > max_mips {
        return Err(TexturePackError::Ktx2Codec(format!(
            "KTX2 mip count {} exceeds max {max_mips} for {width}x{height}",
            mip_levels.len()
        )));
    }

    let mut encoded_levels = Vec::with_capacity(mip_levels.len());
    for (level, pixels) in mip_levels.iter().enumerate() {
        let mip_w = (width >> level).max(1) as usize;
        let mip_h = (height >> level).max(1) as usize;
        let expected = mip_w * mip_h * 4;
        if pixels.len() != expected {
            return Err(TexturePackError::PixelBufferLengthMismatch {
                expected,
                actual: pixels.len(),
            });
        }
        let payload = if zlib_compress {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(pixels)
                .map_err(|e| TexturePackError::Ktx2Codec(format!("zlib write: {e}")))?;
            enc.finish()
                .map_err(|e| TexturePackError::Ktx2Codec(format!("zlib finish: {e}")))?
        } else {
            pixels.to_vec()
        };
        encoded_levels.push((payload, expected as u64));
    }

    let level_count = mip_levels.len() as u32;
    let dfd_offset = KTX2_HEADER_BYTES + mip_levels.len() * KTX2_LEVEL_INDEX_ENTRY_BYTES;
    let dfd = build_rgba8_unorm_dfd();
    let data_start = dfd_offset + dfd.len();
    let total_payload: usize = encoded_levels.iter().map(|(p, _)| (p.len() + 3) & !3).sum();
    let mut out = Vec::with_capacity(data_start + total_payload);

    // 80-byte KTX2 header
    out.extend_from_slice(&KTX2_IDENTIFIER);
    out.extend_from_slice(&VK_FORMAT_R8G8B8A8_UNORM.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // typeSize = 1 for 8-bit channels
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // pixelDepth = 0 (2D)
    out.extend_from_slice(&0u32.to_le_bytes()); // layerCount = 0 (non-array)
    out.extend_from_slice(&1u32.to_le_bytes()); // faceCount = 1
    out.extend_from_slice(&level_count.to_le_bytes());
    let scheme = if zlib_compress {
        KTX2_SUPERCOMPRESSION_ZLIB
    } else {
        KTX2_SUPERCOMPRESSION_NONE
    };
    out.extend_from_slice(&scheme.to_le_bytes());
    out.extend_from_slice(&(dfd_offset as u32).to_le_bytes()); // dfdByteOffset
    out.extend_from_slice(&(dfd.len() as u32).to_le_bytes()); // dfdByteLength
    out.extend_from_slice(&0u32.to_le_bytes()); // kvdByteOffset
    out.extend_from_slice(&0u32.to_le_bytes()); // kvdByteLength
    out.extend_from_slice(&0u64.to_le_bytes()); // sgdByteOffset
    out.extend_from_slice(&0u64.to_le_bytes()); // sgdByteLength
    debug_assert_eq!(out.len(), KTX2_HEADER_BYTES);

    // Level index: store payloads in KTX2 order (smallest mip first in file
    // body, level index still ordered 0..level_count from largest to smallest),
    // with 4-byte aligned offsets matching texelBlockSize = 4.
    let mut offsets = vec![0u64; encoded_levels.len()];
    let mut cursor = data_start as u64;
    for level in (0..encoded_levels.len()).rev() {
        cursor = (cursor + 3) & !3;
        offsets[level] = cursor;
        cursor += encoded_levels[level].0.len() as u64;
    }
    for (level, (payload, uncompressed)) in encoded_levels.iter().enumerate() {
        out.extend_from_slice(&offsets[level].to_le_bytes());
        out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        out.extend_from_slice(&uncompressed.to_le_bytes());
    }
    debug_assert_eq!(out.len(), dfd_offset);
    out.extend_from_slice(&dfd);
    debug_assert_eq!(out.len(), data_start);
    for level in (0..encoded_levels.len()).rev() {
        while (out.len() & 3) != 0 {
            out.push(0);
        }
        debug_assert_eq!(out.len() as u64, offsets[level]);
        out.extend_from_slice(&encoded_levels[level].0);
    }
    Ok(out)
}
