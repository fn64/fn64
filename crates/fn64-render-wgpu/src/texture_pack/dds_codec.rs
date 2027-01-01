//! Clean-room pure-Rust DirectDraw Surface (`.dds`) decoder for Presentation-only
//! community HD texture packs (RT64 `.rtz` and Rice `.dds`).
//!
//! ## Clean-room provenance
//! - Container framing: Microsoft DirectDraw Surface (DDS) File Format
//!   Specification (`DDS_HEADER`, `DDS_PIXELFORMAT`, `DDS_HEADER_DXT10`).
//! - Block decompression: Khronos *Data Format Specification* v1.3
//!   (S3TC/BC1/BC2/BC3 sec. 17 and BPTC/BC7 sec. 19).
//!
//! ## Supported DDS formats (all decoded to RGBA8 mip chains)
//! - Uncompressed 32-bit: `RGBA8_UNORM`, `RGBA8_UNORM_SRGB`, `BGRA8_UNORM`,
//!   `BGRA8_UNORM_SRGB`, `BGRX8_UNORM`, `BGRX8_UNORM_SRGB`, plus legacy
//!   `DDPF_RGB` 24-bit/32-bit RGBA/BGRA/RGBX/BGRX/RGB/BGR bitmasks.
//! - Block-compressed:
//!   - **BC1 / DXT1** (`FourCC "DXT1"`, `DXGI_FORMAT_BC1_UNORM` / `_SRGB`)
//!   - **BC2 / DXT3** (`FourCC "DXT3"`, `DXGI_FORMAT_BC2_UNORM` / `_SRGB`)
//!   - **BC3 / DXT5** (`FourCC "DXT5"`, `DXGI_FORMAT_BC3_UNORM` / `_SRGB`)
//!   - **BC7** (`DXGI_FORMAT_BC7_UNORM` / `_SRGB`, modes 0..=7)
//!
//! Unsupported DXGI formats, 3D/cubemap/array surfaces, oversized dimensions
//! (`> 4096x4096`), or truncated payloads fail loudly with typed
//! `TexturePackError::DdsCodec` errors and never panic.
//!
//! Color-space note: matching `ktx2_codec.rs`, both `*_UNORM` and `*_SRGB`
//! surfaces upload as `wgpu::TextureFormat::Rgba8Unorm` so N64 RDP display-space
//! combiner math matches authored textures 1:1.

use super::{DecodedTexture, TextureOverrideImage, TexturePackError, MAX_OVERRIDE_TEXTURE_DIM};

const DDS_MAGIC: [u8; 4] = *b"DDS ";
const DDS_HEADER_BYTES: usize = 124;
const DDS_PIXELFORMAT_BYTES: usize = 32;
const DDS_DXT10_HEADER_BYTES: usize = 20;

const DDPF_ALPHAPIXELS: u32 = 0x0000_0001;
const DDPF_FOURCC: u32 = 0x0000_0004;
const DDPF_RGB: u32 = 0x0000_0040;

const DDSCAPS2_CUBEMAP: u32 = 0x0000_0200;
const DDSCAPS2_VOLUME: u32 = 0x0020_0000;

const D3D10_RESOURCE_DIMENSION_TEXTURE2D: u32 = 3;
const DDS_RESOURCE_MISC_TEXTURECUBE: u32 = 0x4;

// Standard DXGI_FORMAT values (Microsoft DirectX DXGI specification).
pub const DXGI_FORMAT_R8G8B8A8_UNORM: u32 = 28;
pub const DXGI_FORMAT_R8G8B8A8_UNORM_SRGB: u32 = 29;
pub const DXGI_FORMAT_BC1_UNORM: u32 = 71;
pub const DXGI_FORMAT_BC1_UNORM_SRGB: u32 = 72;
pub const DXGI_FORMAT_BC2_UNORM: u32 = 74;
pub const DXGI_FORMAT_BC2_UNORM_SRGB: u32 = 75;
pub const DXGI_FORMAT_BC3_UNORM: u32 = 77;
pub const DXGI_FORMAT_BC3_UNORM_SRGB: u32 = 78;
pub const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;
pub const DXGI_FORMAT_B8G8R8X8_UNORM: u32 = 88;
pub const DXGI_FORMAT_B8G8R8A8_UNORM_SRGB: u32 = 91;
pub const DXGI_FORMAT_B8G8R8X8_UNORM_SRGB: u32 = 93;
pub const DXGI_FORMAT_BC7_UNORM: u32 = 98;
pub const DXGI_FORMAT_BC7_UNORM_SRGB: u32 = 99;

/// Supported DDS surface pixel formats decoded by fn64.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DdsPixelFormat {
    Rgba8,
    Bgra8,
    Rgbx8,
    Bgrx8,
    Rgb24,
    Bgr24,
    Bc1,
    Bc2,
    Bc3,
    Bc7,
}

impl DdsPixelFormat {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rgba8 => "RGBA8",
            Self::Bgra8 => "BGRA8",
            Self::Rgbx8 => "RGBX8",
            Self::Bgrx8 => "BGRX8",
            Self::Rgb24 => "RGB24",
            Self::Bgr24 => "BGR24",
            Self::Bc1 => "BC1/DXT1",
            Self::Bc2 => "BC2/DXT3",
            Self::Bc3 => "BC3/DXT5",
            Self::Bc7 => "BC7",
        }
    }

    fn mip_byte_size(self, width: u32, height: u32) -> Option<usize> {
        let w = usize::try_from(width).ok()?;
        let h = usize::try_from(height).ok()?;
        match self {
            Self::Rgba8 | Self::Bgra8 | Self::Rgbx8 | Self::Bgrx8 => {
                w.checked_mul(h)?.checked_mul(4)
            }
            Self::Rgb24 | Self::Bgr24 => w.checked_mul(h)?.checked_mul(3),
            Self::Bc1 => {
                let bx = w.div_ceil(4).max(1);
                let by = h.div_ceil(4).max(1);
                bx.checked_mul(by)?.checked_mul(8)
            }
            Self::Bc2 | Self::Bc3 | Self::Bc7 => {
                let bx = w.div_ceil(4).max(1);
                let by = h.div_ceil(4).max(1);
                bx.checked_mul(by)?.checked_mul(16)
            }
        }
    }
}

/// Validated DDS header summary returned by [`preflight_dds_header`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DdsHeaderInfo {
    pub width: u32,
    pub height: u32,
    pub mip_count: u32,
    pub format: DdsPixelFormat,
    pub data_offset: usize,
}

#[inline]
fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Validate a DDS header (at most 148 bytes required) without decoding pixels.
pub fn preflight_dds_header(bytes: &[u8]) -> Result<DdsHeaderInfo, TexturePackError> {
    if bytes.len() < 4 + DDS_HEADER_BYTES || bytes[..4] != DDS_MAGIC {
        return Err(TexturePackError::DdsCodec(
            "missing or invalid DDS magic/header".into(),
        ));
    }
    let header_size = read_u32_le(bytes, 4) as usize;
    if header_size != DDS_HEADER_BYTES {
        return Err(TexturePackError::DdsCodec(format!(
            "invalid DDS_HEADER dwSize {header_size} (expected {DDS_HEADER_BYTES})"
        )));
    }
    let height = read_u32_le(bytes, 12);
    let width = read_u32_le(bytes, 16);
    let raw_mip_count = read_u32_le(bytes, 28);
    let pf_size = read_u32_le(bytes, 76) as usize;
    let pf_flags = read_u32_le(bytes, 80);
    let fourcc: [u8; 4] = bytes[84..88].try_into().unwrap();
    let rgb_bit_count = read_u32_le(bytes, 88);
    let r_mask = read_u32_le(bytes, 92);
    let g_mask = read_u32_le(bytes, 96);
    let b_mask = read_u32_le(bytes, 100);
    let a_mask = read_u32_le(bytes, 104);
    let caps2 = read_u32_le(bytes, 112);

    if pf_size != DDS_PIXELFORMAT_BYTES {
        return Err(TexturePackError::DdsCodec(format!(
            "invalid DDS_PIXELFORMAT dwSize {pf_size} (expected {DDS_PIXELFORMAT_BYTES})"
        )));
    }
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
    if (caps2 & DDSCAPS2_CUBEMAP) != 0 {
        return Err(TexturePackError::DdsCodec(
            "cubemap DDS textures are not supported".into(),
        ));
    }
    if (caps2 & DDSCAPS2_VOLUME) != 0 {
        return Err(TexturePackError::DdsCodec(
            "3D volume DDS textures are not supported".into(),
        ));
    }

    let mip_count = raw_mip_count.max(1);
    let max_mips = 32 - width.max(height).leading_zeros();
    if mip_count > max_mips {
        return Err(TexturePackError::DdsCodec(format!(
            "DDS mipMapCount {mip_count} exceeds maximum {max_mips} for {width}x{height}"
        )));
    }

    let (format, data_offset) = if (pf_flags & DDPF_FOURCC) != 0 {
        match &fourcc {
            b"DXT1" => (DdsPixelFormat::Bc1, 4 + DDS_HEADER_BYTES),
            b"DXT3" => (DdsPixelFormat::Bc2, 4 + DDS_HEADER_BYTES),
            b"DXT5" => (DdsPixelFormat::Bc3, 4 + DDS_HEADER_BYTES),
            b"DX10" => {
                let dxt10_end = 4 + DDS_HEADER_BYTES + DDS_DXT10_HEADER_BYTES;
                if bytes.len() < dxt10_end {
                    return Err(TexturePackError::DdsCodec(
                        "truncated DDS_HEADER_DXT10 extension".into(),
                    ));
                }
                let dxgi_format = read_u32_le(bytes, 128);
                let resource_dim = read_u32_le(bytes, 132);
                let misc_flag = read_u32_le(bytes, 136);
                let array_size = read_u32_le(bytes, 140);
                if resource_dim != D3D10_RESOURCE_DIMENSION_TEXTURE2D {
                    return Err(TexturePackError::DdsCodec(format!(
                        "unsupported DX10 resourceDimension {resource_dim} (expected 2D texture)"
                    )));
                }
                if (misc_flag & DDS_RESOURCE_MISC_TEXTURECUBE) != 0 {
                    return Err(TexturePackError::DdsCodec(
                        "DX10 cubemap DDS textures are not supported".into(),
                    ));
                }
                if array_size > 1 {
                    return Err(TexturePackError::DdsCodec(format!(
                        "DX10 texture array (arraySize={array_size}) is not supported"
                    )));
                }
                let fmt = match dxgi_format {
                    DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => {
                        DdsPixelFormat::Rgba8
                    }
                    DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => {
                        DdsPixelFormat::Bgra8
                    }
                    DXGI_FORMAT_B8G8R8X8_UNORM | DXGI_FORMAT_B8G8R8X8_UNORM_SRGB => {
                        DdsPixelFormat::Bgrx8
                    }
                    DXGI_FORMAT_BC1_UNORM | DXGI_FORMAT_BC1_UNORM_SRGB => DdsPixelFormat::Bc1,
                    DXGI_FORMAT_BC2_UNORM | DXGI_FORMAT_BC2_UNORM_SRGB => DdsPixelFormat::Bc2,
                    DXGI_FORMAT_BC3_UNORM | DXGI_FORMAT_BC3_UNORM_SRGB => DdsPixelFormat::Bc3,
                    DXGI_FORMAT_BC7_UNORM | DXGI_FORMAT_BC7_UNORM_SRGB => DdsPixelFormat::Bc7,
                    other => {
                        return Err(TexturePackError::DdsCodec(format!(
                            "unsupported DDS DXGI format {other} (supported: RGBA8/BGRA8/BGRX8, BC1/DXT1, BC2/DXT3, BC3/DXT5, BC7)"
                        )));
                    }
                };
                (fmt, dxt10_end)
            }
            other => {
                let code = String::from_utf8_lossy(other);
                return Err(TexturePackError::DdsCodec(format!(
                    "unsupported DDS FourCC {code:?} (supported: DXT1, DXT3, DXT5, DX10)"
                )));
            }
        }
    } else if (pf_flags & DDPF_RGB) != 0 {
        let has_alpha = (pf_flags & DDPF_ALPHAPIXELS) != 0;
        let fmt = match (rgb_bit_count, r_mask, g_mask, b_mask, a_mask, has_alpha) {
            (32, 0x0000_00FF, 0x0000_FF00, 0x00FF_0000, 0xFF00_0000, true) => {
                DdsPixelFormat::Rgba8
            }
            (32, 0x0000_00FF, 0x0000_FF00, 0x00FF_0000, _, false) => DdsPixelFormat::Rgbx8,
            (32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000, true) => {
                DdsPixelFormat::Bgra8
            }
            (32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, _, false) => DdsPixelFormat::Bgrx8,
            (24, 0x0000_00FF, 0x0000_FF00, 0x00FF_0000, _, _) => DdsPixelFormat::Rgb24,
            (24, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, _, _) => DdsPixelFormat::Bgr24,
            _ => {
                return Err(TexturePackError::DdsCodec(format!(
                    "unsupported uncompressed DDS RGB format ({rgb_bit_count}-bit, masks R={r_mask:#010x} G={g_mask:#010x} B={b_mask:#010x} A={a_mask:#010x})"
                )));
            }
        };
        (fmt, 4 + DDS_HEADER_BYTES)
    } else {
        return Err(TexturePackError::DdsCodec(format!(
            "unsupported DDS pixel format flags {pf_flags:#010x}"
        )));
    };

    Ok(DdsHeaderInfo {
        width,
        height,
        mip_count,
        format,
        data_offset,
    })
}

/// Decode a DDS 2D texture into an RGBA8 mipmap chain ready for GPU upload.
pub fn decode_dds(bytes: &[u8]) -> Result<TextureOverrideImage, TexturePackError> {
    let info = preflight_dds_header(bytes)?;
    let mut offset = info.data_offset;
    let mut mip_levels = Vec::with_capacity(info.mip_count as usize);

    for level in 0..info.mip_count {
        let mip_w = (info.width >> level).max(1);
        let mip_h = (info.height >> level).max(1);
        let needed = info
            .format
            .mip_byte_size(mip_w, mip_h)
            .ok_or(TexturePackError::InvalidDimensions {
                width: mip_w,
                height: mip_h,
            })?;
        let end = offset
            .checked_add(needed)
            .ok_or_else(|| TexturePackError::DdsCodec("DDS mip offset overflow".into()))?;
        if end > bytes.len() {
            return Err(TexturePackError::DdsCodec(format!(
                "truncated DDS mip {level} ({mip_w}x{mip_h} {} needs {needed} bytes, {} remaining)",
                info.format.name(),
                bytes.len().saturating_sub(offset)
            )));
        }
        let src = &bytes[offset..end];
        offset = end;
        let rgba = decode_dds_mip(info.format, src, mip_w, mip_h);
        mip_levels.push(rgba);
    }

    if mip_levels.len() == 1 {
        let base = mip_levels.pop().expect("mip 0 decoded");
        let decoded = DecodedTexture::try_new(info.width, info.height, base)?;
        return Ok(TextureOverrideImage::from_decoded_with_mipmaps(decoded));
    }
    TextureOverrideImage::try_new(info.width, info.height, mip_levels)
}

fn decode_dds_mip(format: DdsPixelFormat, src: &[u8], width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    match format {
        DdsPixelFormat::Rgba8 => src.to_vec(),
        DdsPixelFormat::Rgbx8 => {
            let mut out = src.to_vec();
            for px in out.chunks_exact_mut(4) {
                px[3] = 255;
            }
            out
        }
        DdsPixelFormat::Bgra8 => {
            let mut out = Vec::with_capacity(w * h * 4);
            for px in src.chunks_exact(4) {
                out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
            out
        }
        DdsPixelFormat::Bgrx8 => {
            let mut out = Vec::with_capacity(w * h * 4);
            for px in src.chunks_exact(4) {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
            out
        }
        DdsPixelFormat::Rgb24 => {
            let mut out = Vec::with_capacity(w * h * 4);
            for px in src.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        DdsPixelFormat::Bgr24 => {
            let mut out = Vec::with_capacity(w * h * 4);
            for px in src.chunks_exact(3) {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
            out
        }
        DdsPixelFormat::Bc1 => decode_bc_surface(src, w, h, 8, decode_bc1_block),
        DdsPixelFormat::Bc2 => decode_bc_surface(src, w, h, 16, decode_bc2_block),
        DdsPixelFormat::Bc3 => decode_bc_surface(src, w, h, 16, decode_bc3_block),
        DdsPixelFormat::Bc7 => decode_bc_surface(src, w, h, 16, decode_bc7_block),
    }
}

fn decode_bc_surface(
    src: &[u8],
    width: usize,
    height: usize,
    block_bytes: usize,
    decode_block: fn(&[u8], &mut [[u8; 4]; 16]),
) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 4];
    let blocks_x = width.div_ceil(4).max(1);
    let blocks_y = height.div_ceil(4).max(1);
    let mut block_px = [[0u8; 4]; 16];

    for by in 0..blocks_y {
        for bx in 0..blocks_x {
            let block_idx = by * blocks_x + bx;
            let block = &src[block_idx * block_bytes..(block_idx + 1) * block_bytes];
            decode_block(block, &mut block_px);
            for py in 0..4 {
                let y = by * 4 + py;
                if y >= height {
                    continue;
                }
                for px in 0..4 {
                    let x = bx * 4 + px;
                    if x >= width {
                        continue;
                    }
                    let dst = (y * width + x) * 4;
                    out[dst..dst + 4].copy_from_slice(&block_px[py * 4 + px]);
                }
            }
        }
    }
    out
}

#[inline]
fn rgb565_to_rgb8(v: u16) -> [u8; 3] {
    let r5 = ((v >> 11) & 0x1F) as u8;
    let g6 = ((v >> 5) & 0x3F) as u8;
    let b5 = (v & 0x1F) as u8;
    [
        (r5 << 3) | (r5 >> 2),
        (g6 << 2) | (g6 >> 4),
        (b5 << 3) | (b5 >> 2),
    ]
}

fn decode_bc1_color_palette(c0: u16, c1: u16, allow_punchthrough: bool) -> [[u8; 4]; 4] {
    let rgb0 = rgb565_to_rgb8(c0);
    let rgb1 = rgb565_to_rgb8(c1);
    if !allow_punchthrough || c0 > c1 {
        let c2 = [
            ((2 * u16::from(rgb0[0]) + u16::from(rgb1[0]) + 1) / 3) as u8,
            ((2 * u16::from(rgb0[1]) + u16::from(rgb1[1]) + 1) / 3) as u8,
            ((2 * u16::from(rgb0[2]) + u16::from(rgb1[2]) + 1) / 3) as u8,
            255,
        ];
        let c3 = [
            ((u16::from(rgb0[0]) + 2 * u16::from(rgb1[0]) + 1) / 3) as u8,
            ((u16::from(rgb0[1]) + 2 * u16::from(rgb1[1]) + 1) / 3) as u8,
            ((u16::from(rgb0[2]) + 2 * u16::from(rgb1[2]) + 1) / 3) as u8,
            255,
        ];
        [
            [rgb0[0], rgb0[1], rgb0[2], 255],
            [rgb1[0], rgb1[1], rgb1[2], 255],
            c2,
            c3,
        ]
    } else {
        let c2 = [
            ((u16::from(rgb0[0]) + u16::from(rgb1[0])) / 2) as u8,
            ((u16::from(rgb0[1]) + u16::from(rgb1[1])) / 2) as u8,
            ((u16::from(rgb0[2]) + u16::from(rgb1[2])) / 2) as u8,
            255,
        ];
        [
            [rgb0[0], rgb0[1], rgb0[2], 255],
            [rgb1[0], rgb1[1], rgb1[2], 255],
            c2,
            [0, 0, 0, 0],
        ]
    }
}

fn decode_bc1_block(block: &[u8], out: &mut [[u8; 4]; 16]) {
    let c0 = u16::from_le_bytes([block[0], block[1]]);
    let c1 = u16::from_le_bytes([block[2], block[3]]);
    let indices = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
    let palette = decode_bc1_color_palette(c0, c1, true);
    for (i, dst) in out.iter_mut().enumerate() {
        let idx = ((indices >> (i * 2)) & 0x3) as usize;
        *dst = palette[idx];
    }
}

fn decode_bc2_block(block: &[u8], out: &mut [[u8; 4]; 16]) {
    let alpha_bits = u64::from_le_bytes(block[0..8].try_into().unwrap());
    let c0 = u16::from_le_bytes([block[8], block[9]]);
    let c1 = u16::from_le_bytes([block[10], block[11]]);
    let indices = u32::from_le_bytes([block[12], block[13], block[14], block[15]]);
    let palette = decode_bc1_color_palette(c0, c1, false);
    for (i, dst) in out.iter_mut().enumerate() {
        let idx = ((indices >> (i * 2)) & 0x3) as usize;
        let a4 = ((alpha_bits >> (i * 4)) & 0xF) as u8;
        let mut px = palette[idx];
        px[3] = (a4 << 4) | a4;
        *dst = px;
    }
}

fn decode_bc3_block(block: &[u8], out: &mut [[u8; 4]; 16]) {
    let a0 = block[0];
    let a1 = block[1];
    let mut alpha_pal = [0u8; 8];
    alpha_pal[0] = a0;
    alpha_pal[1] = a1;
    if a0 > a1 {
        for i in 1..=6 {
            alpha_pal[i + 1] =
                (((7 - i) as u16 * u16::from(a0) + i as u16 * u16::from(a1) + 3) / 7) as u8;
        }
    } else {
        for i in 1..=4 {
            alpha_pal[i + 1] =
                (((5 - i) as u16 * u16::from(a0) + i as u16 * u16::from(a1) + 2) / 5) as u8;
        }
        alpha_pal[6] = 0;
        alpha_pal[7] = 255;
    }
    let mut alpha_idx_bits = 0u64;
    for i in 0..6 {
        alpha_idx_bits |= u64::from(block[2 + i]) << (i * 8);
    }

    let c0 = u16::from_le_bytes([block[8], block[9]]);
    let c1 = u16::from_le_bytes([block[10], block[11]]);
    let indices = u32::from_le_bytes([block[12], block[13], block[14], block[15]]);
    let palette = decode_bc1_color_palette(c0, c1, false);
    for (i, dst) in out.iter_mut().enumerate() {
        let c_idx = ((indices >> (i * 2)) & 0x3) as usize;
        let a_idx = ((alpha_idx_bits >> (i * 3)) & 0x7) as usize;
        let mut px = palette[c_idx];
        px[3] = alpha_pal[a_idx];
        *dst = px;
    }
}

// ---------------------------------------------------------------------------
// BC7 (BPTC UNORM, Khronos Data Format Specification v1.3 sec. 19)
// ---------------------------------------------------------------------------

struct Bc7ModeInfo {
    subsets: usize,
    partition_bits: u32,
    rotation_bits: u32,
    index_selection_bits: u32,
    color_bits: u32,
    alpha_bits: u32,
    endpoint_pbits: bool,
    shared_pbits: bool,
    index_bits: u32,
    secondary_index_bits: u32,
}

const BC7_MODES: [Bc7ModeInfo; 8] = [
    Bc7ModeInfo {
        subsets: 3,
        partition_bits: 4,
        rotation_bits: 0,
        index_selection_bits: 0,
        color_bits: 4,
        alpha_bits: 0,
        endpoint_pbits: true,
        shared_pbits: false,
        index_bits: 3,
        secondary_index_bits: 0,
    },
    Bc7ModeInfo {
        subsets: 2,
        partition_bits: 6,
        rotation_bits: 0,
        index_selection_bits: 0,
        color_bits: 6,
        alpha_bits: 0,
        endpoint_pbits: false,
        shared_pbits: true,
        index_bits: 3,
        secondary_index_bits: 0,
    },
    Bc7ModeInfo {
        subsets: 3,
        partition_bits: 6,
        rotation_bits: 0,
        index_selection_bits: 0,
        color_bits: 5,
        alpha_bits: 0,
        endpoint_pbits: false,
        shared_pbits: false,
        index_bits: 2,
        secondary_index_bits: 0,
    },
    Bc7ModeInfo {
        subsets: 2,
        partition_bits: 6,
        rotation_bits: 0,
        index_selection_bits: 0,
        color_bits: 7,
        alpha_bits: 0,
        endpoint_pbits: true,
        shared_pbits: false,
        index_bits: 2,
        secondary_index_bits: 0,
    },
    Bc7ModeInfo {
        subsets: 1,
        partition_bits: 0,
        rotation_bits: 2,
        index_selection_bits: 1,
        color_bits: 5,
        alpha_bits: 6,
        endpoint_pbits: false,
        shared_pbits: false,
        index_bits: 2,
        secondary_index_bits: 3,
    },
    Bc7ModeInfo {
        subsets: 1,
        partition_bits: 0,
        rotation_bits: 2,
        index_selection_bits: 0,
        color_bits: 7,
        alpha_bits: 8,
        endpoint_pbits: false,
        shared_pbits: false,
        index_bits: 2,
        secondary_index_bits: 2,
    },
    Bc7ModeInfo {
        subsets: 1,
        partition_bits: 0,
        rotation_bits: 0,
        index_selection_bits: 0,
        color_bits: 7,
        alpha_bits: 7,
        endpoint_pbits: true,
        shared_pbits: false,
        index_bits: 4,
        secondary_index_bits: 0,
    },
    Bc7ModeInfo {
        subsets: 2,
        partition_bits: 6,
        rotation_bits: 0,
        index_selection_bits: 0,
        color_bits: 5,
        alpha_bits: 5,
        endpoint_pbits: true,
        shared_pbits: false,
        index_bits: 2,
        secondary_index_bits: 0,
    },
];

// Khronos DFS sec. 19 Table: 2-subset partition assignments (1 bit per texel, bit i = texel i).
const BC7_PART2: [u16; 64] = [
    0xCCCC, 0x8888, 0xEEEE, 0xECC8, 0xC880, 0xFEEC, 0xFEC8, 0xEC80, 0xC800, 0xFFEC, 0xFE80,
    0xE800, 0xFFE8, 0xFF00, 0xFFF0, 0xF000, 0xF710, 0x008E, 0x7100, 0x08CE, 0x008C, 0x7310,
    0x3100, 0x8CCE, 0x088C, 0x3110, 0x6666, 0x366C, 0x17E8, 0x0FF0, 0x718E, 0x399C, 0xAAAA,
    0xF0F0, 0x5A5A, 0x33CC, 0x3C3C, 0x55AA, 0x9696, 0xA55A, 0x73CE, 0x13C8, 0x324C, 0x3BDC,
    0x6996, 0xC33C, 0x9966, 0x0660, 0x0272, 0x04E4, 0x4E40, 0x2720, 0xC936, 0x936C, 0x39C6,
    0x639C, 0x9336, 0x9CC6, 0x817E, 0xE718, 0xCCF0, 0x0FCC, 0x7744, 0xEE22,
];

// Khronos DFS sec. 19 Table: 3-subset partition assignments (2 bits per texel, bits 2*i..2*i+2).
const BC7_PART3: [u32; 64] = [
    0xAA68_5050, 0x6A5A_5040, 0x5A5A_4200, 0x5450_A0A8, 0xA5A5_0000, 0xA0A0_5050, 0x5555_A0A0, 0x5A5A_5050,
    0xAA55_0000, 0xAA55_5500, 0xAAAA_5500, 0x9090_9090, 0x9494_9494, 0xA4A4_A4A4, 0xA9A5_9450, 0x2A0A_4250,
    0xA594_5040, 0x0A42_5054, 0xA5A5_A500, 0x55A0_A0A0, 0xA8A8_5454, 0x6A6A_4040, 0xA4A4_5000, 0x1A1A_0500,
    0x0050_A4A4, 0xAAA5_9090, 0x1469_6914, 0x6969_1400, 0xA085_85A0, 0xAA82_1414, 0x50A4_A450, 0x6A5A_0200,
    0xA9A5_8000, 0x5090_A0A8, 0xA8A0_9050, 0x2424_2424, 0x00AA_5500, 0x2492_4924, 0x2449_9224, 0x50A5_0A50,
    0x500A_A550, 0xAAAA_4444, 0x6666_0000, 0xA5A0_A5A0, 0x50A0_50A0, 0x6928_6928, 0x44AA_AA44, 0x6666_6600,
    0xAA44_4444, 0x54A8_54A8, 0x9580_9580, 0x9696_9600, 0xA854_54A8, 0x8095_9580, 0xAA14_1414, 0x9696_0000,
    0xAAAA_1414, 0xA050_50A0, 0xA0A5_A5A0, 0x9600_0000, 0x4080_4080, 0xA9A8_A9A8, 0xAAAA_AA44, 0x2A4A_5254,
];

const BC7_ANCHOR2: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2,
    8, 2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15,
    2, 2, 15, 15, 15, 15, 15, 2, 2, 15,
];

const BC7_ANCHOR3_1: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];

const BC7_ANCHOR3_2: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];

const BC7_WEIGHTS_2: [u32; 4] = [0, 21, 43, 64];
const BC7_WEIGHTS_3: [u32; 8] = [0, 9, 18, 27, 37, 46, 55, 64];
const BC7_WEIGHTS_4: [u32; 16] = [0, 4, 9, 13, 17, 21, 26, 30, 34, 38, 43, 47, 51, 55, 60, 64];

struct BitReader128 {
    bits: u128,
    pos: u32,
}

impl BitReader128 {
    fn new(block: &[u8]) -> Self {
        let bits = u128::from_le_bytes(block[0..16].try_into().unwrap());
        Self { bits, pos: 0 }
    }

    #[inline]
    fn read(&mut self, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        let mask = (1u128 << count) - 1;
        let val = ((self.bits >> self.pos) & mask) as u32;
        self.pos += count;
        val
    }
}

#[inline]
fn bc7_unquantize(val: u32, prec: u32) -> u8 {
    let shifted = val << (8 - prec);
    (shifted | (shifted >> prec)) as u8
}

#[inline]
fn bc7_interp(e0: u8, e1: u8, weight: u32) -> u8 {
    (((64 - weight) * u32::from(e0) + weight * u32::from(e1) + 32) >> 6) as u8
}

#[inline]
fn bc7_weight(idx: u32, bits: u32) -> u32 {
    match bits {
        2 => BC7_WEIGHTS_2[idx as usize],
        3 => BC7_WEIGHTS_3[idx as usize],
        4 => BC7_WEIGHTS_4[idx as usize],
        _ => 0,
    }
}

fn decode_bc7_block(block: &[u8], out: &mut [[u8; 4]; 16]) {
    let mode_byte = block[0];
    if mode_byte == 0 {
        // Reserved mode in Khronos DFS sec. 19: decodes to transparent black.
        out.fill([0, 0, 0, 0]);
        return;
    }
    let mode_idx = mode_byte.trailing_zeros() as usize;
    let info = &BC7_MODES[mode_idx];
    let mut reader = BitReader128::new(block);
    let _ = reader.read((mode_idx + 1) as u32);

    let partition = reader.read(info.partition_bits) as usize;
    let rotation = reader.read(info.rotation_bits);
    let index_selection = reader.read(info.index_selection_bits);

    let num_endpoints = info.subsets * 2;
    let mut ep = [[0u32; 4]; 6];
    for ch in 0..3 {
        for e in ep.iter_mut().take(num_endpoints) {
            e[ch] = reader.read(info.color_bits);
        }
    }
    if info.alpha_bits > 0 {
        for e in ep.iter_mut().take(num_endpoints) {
            e[3] = reader.read(info.alpha_bits);
        }
    }

    let mut color_prec = info.color_bits;
    let mut alpha_prec = info.alpha_bits;
    if info.endpoint_pbits {
        for e in ep.iter_mut().take(num_endpoints) {
            let p = reader.read(1);
            e[0] = (e[0] << 1) | p;
            e[1] = (e[1] << 1) | p;
            e[2] = (e[2] << 1) | p;
            if info.alpha_bits > 0 {
                e[3] = (e[3] << 1) | p;
            }
        }
        color_prec += 1;
        if info.alpha_bits > 0 {
            alpha_prec += 1;
        }
    } else if info.shared_pbits {
        for s in 0..info.subsets {
            let p = reader.read(1);
            for k in 0..2 {
                let e = &mut ep[s * 2 + k];
                e[0] = (e[0] << 1) | p;
                e[1] = (e[1] << 1) | p;
                e[2] = (e[2] << 1) | p;
            }
        }
        color_prec += 1;
    }

    let mut rgba_ep = [[255u8; 4]; 6];
    for i in 0..num_endpoints {
        rgba_ep[i][0] = bc7_unquantize(ep[i][0], color_prec);
        rgba_ep[i][1] = bc7_unquantize(ep[i][1], color_prec);
        rgba_ep[i][2] = bc7_unquantize(ep[i][2], color_prec);
        rgba_ep[i][3] = if alpha_prec > 0 {
            bc7_unquantize(ep[i][3], alpha_prec)
        } else {
            255
        };
    }

    let subset_of = |i: usize| -> usize {
        match info.subsets {
            1 => 0,
            2 => ((BC7_PART2[partition] >> i) & 1) as usize,
            3 => ((BC7_PART3[partition] >> (i * 2)) & 3) as usize,
            _ => 0,
        }
    };
    let is_anchor = |i: usize| -> bool {
        if i == 0 {
            return true;
        }
        match info.subsets {
            1 => false,
            2 => i == usize::from(BC7_ANCHOR2[partition]),
            3 => {
                i == usize::from(BC7_ANCHOR3_1[partition])
                    || i == usize::from(BC7_ANCHOR3_2[partition])
            }
            _ => false,
        }
    };

    let mut primary_indices = [0u32; 16];
    for (i, slot) in primary_indices.iter_mut().enumerate() {
        let bits = if is_anchor(i) {
            info.index_bits - 1
        } else {
            info.index_bits
        };
        *slot = reader.read(bits);
    }

    let mut secondary_indices = [0u32; 16];
    if info.secondary_index_bits > 0 {
        for (i, slot) in secondary_indices.iter_mut().enumerate() {
            let bits = if i == 0 {
                info.secondary_index_bits - 1
            } else {
                info.secondary_index_bits
            };
            *slot = reader.read(bits);
        }
    }

    for i in 0..16 {
        let s = subset_of(i);
        let e0 = rgba_ep[s * 2];
        let e1 = rgba_ep[s * 2 + 1];

        let (cw, aw) = if info.secondary_index_bits == 0 {
            let w = bc7_weight(primary_indices[i], info.index_bits);
            (w, w)
        } else if index_selection == 0 {
            (
                bc7_weight(primary_indices[i], info.index_bits),
                bc7_weight(secondary_indices[i], info.secondary_index_bits),
            )
        } else {
            (
                bc7_weight(secondary_indices[i], info.secondary_index_bits),
                bc7_weight(primary_indices[i], info.index_bits),
            )
        };

        let mut px = [
            bc7_interp(e0[0], e1[0], cw),
            bc7_interp(e0[1], e1[1], cw),
            bc7_interp(e0[2], e1[2], cw),
            bc7_interp(e0[3], e1[3], aw),
        ];
        match rotation {
            1 => px.swap(0, 3),
            2 => px.swap(1, 3),
            3 => px.swap(2, 3),
            _ => {}
        }
        out[i] = px;
    }
}

/// Build a valid uncompressed DX10 `RGBA8_UNORM` DDS file from tightly packed
/// RGBA8 mip levels (used by synthetic tests and pack tooling).
pub fn encode_dds_rgba8(
    width: u32,
    height: u32,
    mip_levels: &[&[u8]],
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
        return Err(TexturePackError::DdsCodec(
            "DDS requires at least 1 mip level".into(),
        ));
    }
    let mut payload_len = 0usize;
    for (level, pixels) in mip_levels.iter().enumerate() {
        let mw = (width >> level).max(1) as usize;
        let mh = (height >> level).max(1) as usize;
        let expected = mw * mh * 4;
        if pixels.len() != expected {
            return Err(TexturePackError::PixelBufferLengthMismatch {
                expected,
                actual: pixels.len(),
            });
        }
        payload_len += expected;
    }
    let mut out = Vec::with_capacity(4 + DDS_HEADER_BYTES + DDS_DXT10_HEADER_BYTES + payload_len);
    out.extend_from_slice(&DDS_MAGIC);
    let mut header = [0u8; DDS_HEADER_BYTES];
    header[0..4].copy_from_slice(&(DDS_HEADER_BYTES as u32).to_le_bytes());
    // DDSD_CAPS | DDSD_HEIGHT | DDSD_WIDTH | DDSD_PIXELFORMAT | DDSD_MIPMAPCOUNT
    header[4..8].copy_from_slice(&0x0002_100Fu32.to_le_bytes());
    header[8..12].copy_from_slice(&height.to_le_bytes());
    header[12..16].copy_from_slice(&width.to_le_bytes());
    header[16..20].copy_from_slice(&(width * 4).to_le_bytes());
    header[24..28].copy_from_slice(&(mip_levels.len() as u32).to_le_bytes());
    // DDS_PIXELFORMAT at offset 72 inside DDS_HEADER (76 in file)
    header[72..76].copy_from_slice(&(DDS_PIXELFORMAT_BYTES as u32).to_le_bytes());
    header[76..80].copy_from_slice(&DDPF_FOURCC.to_le_bytes());
    header[80..84].copy_from_slice(b"DX10");
    // dwCaps = DDSCAPS_TEXTURE
    header[104..108].copy_from_slice(&0x0000_1000u32.to_le_bytes());
    out.extend_from_slice(&header);

    // DDS_HEADER_DXT10
    out.extend_from_slice(&DXGI_FORMAT_R8G8B8A8_UNORM.to_le_bytes());
    out.extend_from_slice(&D3D10_RESOURCE_DIMENSION_TEXTURE2D.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // miscFlag
    out.extend_from_slice(&1u32.to_le_bytes()); // arraySize
    out.extend_from_slice(&0u32.to_le_bytes()); // miscFlags2

    for pixels in mip_levels {
        out.extend_from_slice(pixels);
    }
    Ok(out)
}
