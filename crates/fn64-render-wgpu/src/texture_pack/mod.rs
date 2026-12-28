//! Stage 6c: Presentation-only HD texture replacement & async texture dumper.
//!
//! Strictly `Presentation`-scoped: never writes guest RDRAM, never alters CPU
//! rasterizers or exact single-sample paths, and never perturbs
//! `SimulationStateDigest`.
//!
//! Directory layout:
//! - Overrides: `<data_dir>/fn64/textures/<rom_sha>/<hash>.{ktx2,png}`
//!   (`.ktx2` takes deterministic precedence over `.png` if both exist).
//! - Async Debug dumps: `<data_dir>/fn64/textures/<rom_sha>/dumps/<hash>.png`
//!   (kept in a separate `dumps/` subdirectory so dumped 1x textures never
//!   accidentally self-override on the next launch).

mod decode_tile;
mod dumper;
mod ktx2_codec;
mod png_codec;
mod staging;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::tmem::{TileBindingParams, TmemGpuProjection};

pub use decode_tile::{
    decode_rdram_texture, decode_tmem_tile, resolve_tile_geometry, ResolvedTileGeometry,
    MAX_N64_TILE_DIM,
};
pub use dumper::{AsyncTextureDumper, DumpEnqueueStatus, DumperStats};
pub use ktx2_codec::{
    decode_ktx2, encode_ktx2_rgba8, VK_FORMAT_B8G8R8A8_SRGB, VK_FORMAT_B8G8R8A8_UNORM,
    VK_FORMAT_R8G8B8A8_SRGB, VK_FORMAT_R8G8B8A8_UNORM,
};
pub use png_codec::{decode_png, encode_rgba8_png};
pub use staging::{
    unsupported_archive_extension, InvalidTextureFile, InvalidTextureFileReason,
    MatchedTextureEntry, StagedTexturePack, TextureFormatConflict, TexturePackDiagnostics,
    TexturePackScanReport, UNSUPPORTED_ARCHIVE_EXTENSIONS,
};

use dumper::DumperMetrics;

/// Maximum dimension accepted for an HD replacement texture along either axis.
pub const MAX_OVERRIDE_TEXTURE_DIM: u32 = 4096;

/// Hard file-size cap when reading an override `.png` or `.ktx2` off disk.
pub const MAX_OVERRIDE_FILE_BYTES: u64 = 64 * 1024 * 1024;

const TEXTURE_HASH_DOMAIN_V1: &[u8] = b"fn64.texture.v1\0";
const OVERRIDE_LOADER_CHANNEL_CAPACITY: usize = 128;

/// Loud typed errors for texture pack configuration, decoding, and I/O.
#[derive(Debug, thiserror::Error)]
pub enum TexturePackError {
    #[error("invalid ROM SHA-256 {raw:?} (expected 64 lowercase ASCII hex digits)")]
    InvalidRomSha256 { raw: String },
    #[error("invalid texture hash {raw:?} (expected 32 lowercase ASCII hex digits)")]
    InvalidTextureHash { raw: String },
    #[error("invalid texture dimensions {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("texture dimensions {width}x{height} exceed limit {max_dim}x{max_dim}")]
    DimensionsExceedLimit {
        width: u32,
        height: u32,
        max_dim: u32,
    },
    #[error("pixel buffer length {actual} does not match expected {expected}")]
    PixelBufferLengthMismatch { expected: usize, actual: usize },
    #[error("override file {path} ({bytes} bytes) exceeds {limit} byte safety limit")]
    OverrideFileTooLarge {
        path: PathBuf,
        bytes: u64,
        limit: u64,
    },
    #[error("cannot enable texture dumping before a dump directory is configured")]
    DumpDirNotConfigured,
    #[error("unbound tile cannot be decoded or hashed")]
    UnboundTile,
    #[error("reversed tile extent low={low_raw:#x} high={high_raw:#x}")]
    ReversedTileExtent { low_raw: u32, high_raw: u32 },
    #[error("unwritten/invalid TMEM byte at address {address:#06x}")]
    InvalidTmemByte { address: u16 },
    #[error("RGBA32 tile base byte address {byte_address:#06x} lies outside low-half TMEM")]
    Rgba32BaseOutsideLowHalf { byte_address: u16 },
    #[error("unsupported tile format={format} pixel_size={pixel_size} lut_mode={lut_mode}")]
    UnsupportedTileFormat {
        format: u32,
        pixel_size: u32,
        lut_mode: u32,
    },
    #[error("PNG codec error: {0}")]
    PngCodec(String),
    #[error("KTX2 codec error: {0}")]
    Ktx2Codec(String),
    #[error("invalid texture pack directory {path}: {reason}")]
    InvalidPackDirectory { path: PathBuf, reason: String },
    #[error("unsupported archive .{extension} at {path} (unpack PNG/KTX2 files into a directory)")]
    UnsupportedArchive { path: PathBuf, extension: String },
    #[error("texture pack staging canceled")]
    StagingCanceled,
    #[error("texture pack validation rejected ({count} invalid file(s); e.g. {summary})")]
    ValidationRejected { count: usize, summary: String },
    #[error("texture pack I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Validated 64-character lowercase hex SHA-256 ROM identifier.
///
/// Prevents path traversal (`..`, `/`, `\`) from ever entering `<rom_sha>`
/// path construction.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RomSha256(String);

impl RomSha256 {
    pub fn try_new(raw: impl AsRef<str>) -> Result<Self, TexturePackError> {
        let s = raw.as_ref();
        if s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            Ok(Self(s.to_owned()))
        } else {
            Err(TexturePackError::InvalidRomSha256 { raw: s.to_owned() })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RomSha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 128-bit content hash (32 lowercase hex characters) of a canonically decoded
/// N64 texture (`domain || width_be || height_be || rgba8`).
///
/// Invariant to TMEM word offset and RDRAM address, while distinguishing
/// palette-swapped CI4/CI8 textures and self-verifying across PNG dump/decode
/// round-trips.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TextureHash([u8; 16]);

impl TextureHash {
    pub fn from_rgba8(width: u32, height: u32, rgba8: &[u8]) -> Result<Self, TexturePackError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(TexturePackError::InvalidDimensions { width, height })?;
        if width == 0 || height == 0 {
            return Err(TexturePackError::InvalidDimensions { width, height });
        }
        if rgba8.len() != expected {
            return Err(TexturePackError::PixelBufferLengthMismatch {
                expected,
                actual: rgba8.len(),
            });
        }
        let mut hasher = Sha256::new();
        hasher.update(TEXTURE_HASH_DOMAIN_V1);
        hasher.update(width.to_be_bytes());
        hasher.update(height.to_be_bytes());
        hasher.update(rgba8);
        let full = hasher.finalize();
        let mut out = [0u8; 16];
        out.copy_from_slice(&full[..16]);
        Ok(Self(out))
    }

    pub fn from_decoded(texture: &DecodedTexture) -> Self {
        Self::from_rgba8(texture.width, texture.height, &texture.rgba8)
            .expect("DecodedTexture invariants already validated")
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(32);
        for &b in &self.0 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
        out
    }
}

impl fmt::Display for TextureHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for TextureHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TextureHash({})", self.to_hex())
    }
}

impl FromStr for TextureHash {
    type Err = TexturePackError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 32 {
            return Err(TexturePackError::InvalidTextureHash { raw: s.to_owned() });
        }
        let mut bytes = [0u8; 16];
        let raw = s.as_bytes();
        for i in 0..16 {
            let hi = decode_hex_nibble(raw[i * 2])
                .ok_or_else(|| TexturePackError::InvalidTextureHash { raw: s.to_owned() })?;
            let lo = decode_hex_nibble(raw[i * 2 + 1])
                .ok_or_else(|| TexturePackError::InvalidTextureHash { raw: s.to_owned() })?;
            bytes[i] = (hi << 4) | lo;
        }
        Ok(Self(bytes))
    }
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Canonical decoded RGBA8888 texture image (`width * height * 4 == rgba8.len()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedTexture {
    width: u32,
    height: u32,
    rgba8: Vec<u8>,
}

impl DecodedTexture {
    pub fn try_new(width: u32, height: u32, rgba8: Vec<u8>) -> Result<Self, TexturePackError> {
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
        Ok(Self {
            width,
            height,
            rgba8,
        })
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub fn rgba8(&self) -> &[u8] {
        &self.rgba8
    }

    pub fn hash(&self) -> TextureHash {
        TextureHash::from_decoded(self)
    }
}

/// Decoded HD replacement image with 1 or more RGBA8 mip levels ready for GPU
/// upload (`wgpu::TextureFormat::Rgba8Unorm`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureOverrideImage {
    width: u32,
    height: u32,
    mip_levels: Vec<Vec<u8>>,
}

impl TextureOverrideImage {
    pub fn try_new(
        width: u32,
        height: u32,
        mip_levels: Vec<Vec<u8>>,
    ) -> Result<Self, TexturePackError> {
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
            return Err(TexturePackError::InvalidDimensions { width, height });
        }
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
        }
        Ok(Self {
            width,
            height,
            mip_levels,
        })
    }

    pub fn from_decoded(decoded: DecodedTexture) -> Self {
        Self {
            width: decoded.width,
            height: decoded.height,
            mip_levels: vec![decoded.rgba8],
        }
    }

    /// Build a full 2x2 box-filtered mipmap chain down to 1x1 for single-level
    /// sources (such as PNG overrides) to avoid minification aliasing on the
    /// presentation pass. RGB channels are alpha-weighted so cutout sprites do
    /// not bleed dark borders when minified.
    pub fn from_decoded_with_mipmaps(decoded: DecodedTexture) -> Self {
        let width = decoded.width;
        let height = decoded.height;
        let max_mips = (32 - width.max(height).leading_zeros()) as usize;
        let mut mip_levels = Vec::with_capacity(max_mips);
        mip_levels.push(decoded.rgba8);
        let mut prev_w = width as usize;
        let mut prev_h = height as usize;
        while prev_w > 1 || prev_h > 1 {
            let next_w = (prev_w / 2).max(1);
            let next_h = (prev_h / 2).max(1);
            let prev = mip_levels.last().expect("mip 0 pushed");
            let next = downsample_rgba8_box_2x2(prev, prev_w, prev_h, next_w, next_h);
            mip_levels.push(next);
            prev_w = next_w;
            prev_h = next_h;
        }
        Self {
            width,
            height,
            mip_levels,
        }
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub fn mip_levels(&self) -> &[Vec<u8>] {
        &self.mip_levels
    }

    pub fn mip_level_count(&self) -> u32 {
        self.mip_levels.len() as u32
    }
}

fn downsample_rgba8_box_2x2(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    let mut dst = vec![0u8; dst_w * dst_h * 4];
    for y in 0..dst_h {
        let sy0 = (y * 2).min(src_h - 1);
        let sy1 = (y * 2 + 1).min(src_h - 1);
        for x in 0..dst_w {
            let sx0 = (x * 2).min(src_w - 1);
            let sx1 = (x * 2 + 1).min(src_w - 1);
            let coords = [(sx0, sy0), (sx1, sy0), (sx0, sy1), (sx1, sy1)];
            let mut sum_a = 0u32;
            let mut sum_r_w = 0u32;
            let mut sum_g_w = 0u32;
            let mut sum_b_w = 0u32;
            let mut sum_r = 0u32;
            let mut sum_g = 0u32;
            let mut sum_b = 0u32;
            for (sx, sy) in coords {
                let idx = (sy * src_w + sx) * 4;
                let r = u32::from(src[idx]);
                let g = u32::from(src[idx + 1]);
                let b = u32::from(src[idx + 2]);
                let a = u32::from(src[idx + 3]);
                sum_a += a;
                sum_r += r;
                sum_g += g;
                sum_b += b;
                sum_r_w += r * a;
                sum_g_w += g * a;
                sum_b_w += b * a;
            }
            let out = (y * dst_w + x) * 4;
            let (r, g, b) = if sum_a > 0 {
                let half = sum_a / 2;
                (
                    ((sum_r_w + half) / sum_a) as u8,
                    ((sum_g_w + half) / sum_a) as u8,
                    ((sum_b_w + half) / sum_a) as u8,
                )
            } else {
                (
                    ((sum_r + 2) / 4) as u8,
                    ((sum_g + 2) / 4) as u8,
                    ((sum_b + 2) / 4) as u8,
                )
            };
            dst[out] = r;
            dst[out + 1] = g;
            dst[out + 2] = b;
            dst[out + 3] = ((sum_a + 2) / 4) as u8;
        }
    }
    dst
}

/// On-disk format of a discovered texture override file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextureOverrideFormat {
    Png,
    Ktx2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureOverrideEntry {
    pub path: PathBuf,
    pub format: TextureOverrideFormat,
}

/// Non-blocking result of polling the background HD override loader.
#[derive(Debug)]
pub enum OverrideLoadStatus {
    /// No override exists in the index for this texture hash.
    NotIndexed,
    /// Override decode is queued or running on `"fn64-texture-loader"`; render
    /// with the native TMEM texture for this frame until the callback wakes.
    Pending,
    /// Decoded override (including mipmaps) is ready for GPU upload.
    Ready(TextureOverrideImage),
    /// Disk I/O or codec decode failed; error message preserved for loud log.
    Failed(String),
}

/// Canonical root textures directory: `<data_dir>/fn64/textures`, or
/// `.fn64/textures` when no platform data dir is supplied.
pub fn textures_root_dir(data_dir: Option<&Path>) -> PathBuf {
    data_dir
        .map(|d| d.join("fn64").join("textures"))
        .unwrap_or_else(|| PathBuf::from(".fn64").join("textures"))
}

/// Canonical per-ROM texture override directory: `<textures_root>/<rom_sha>`.
pub fn rom_textures_dir(textures_root: &Path, rom_sha: &RomSha256) -> PathBuf {
    textures_root.join(rom_sha.as_str())
}

/// Canonical per-ROM texture dump directory: `<textures_root>/<rom_sha>/dumps`.
pub fn rom_texture_dumps_dir(textures_root: &Path, rom_sha: &RomSha256) -> PathBuf {
    rom_textures_dir(textures_root, rom_sha).join("dumps")
}

/// Configuration for Presentation-only HD texture overrides and async dumping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TexturePackConfig {
    pub override_dir: PathBuf,
    pub dump_dir: PathBuf,
    pub overrides_enabled: bool,
    pub dump_enabled: bool,
}

impl TexturePackConfig {
    /// Construct canonical paths `<textures_root>/<rom_sha>` (overrides) and
    /// `<textures_root>/<rom_sha>/dumps` (async dumps).
    pub fn for_rom(textures_root: &Path, rom_sha: &RomSha256) -> Self {
        Self {
            override_dir: rom_textures_dir(textures_root, rom_sha),
            dump_dir: rom_texture_dumps_dir(textures_root, rom_sha),
            overrides_enabled: true,
            dump_enabled: false,
        }
    }
}

/// In-memory index of override files in `<data_dir>/fn64/textures/<rom_sha>`.
///
/// Built once on startup/reload so the render path performs zero filesystem
/// syscalls for non-overridden textures.
#[derive(Clone, Debug, Default)]
pub struct TexturePackIndex {
    entries: HashMap<TextureHash, TextureOverrideEntry>,
}

impl TexturePackIndex {
    /// Scan `override_dir` for `<32-hex-hash>.{ktx2,png}` files, validating
    /// headers, dimensions, paths, and format precedence.
    ///
    /// A missing directory yields an empty index (`Ok`), so games without an HD
    /// texture pack start cleanly without creating empty folders. When both
    /// `<hash>.ktx2` and `<hash>.png` exist, `.ktx2` wins deterministically.
    pub fn scan_dir(override_dir: &Path) -> Result<Self, TexturePackError> {
        Ok(Self::stage_dir(override_dir, None, None, true)?.index)
    }

    /// Stage and validate `override_dir` completely off-lock, returning both
    /// the ready-to-swap index and a deterministic per-file diagnostic report.
    pub fn stage_dir(
        override_dir: &Path,
        dump_dir: Option<&Path>,
        cancel: Option<&AtomicBool>,
        allow_missing: bool,
    ) -> Result<StagedTexturePack, TexturePackError> {
        staging::stage_dir_inner(override_dir, dump_dir, cancel, allow_missing, true, None)
    }

    /// Metadata-only directory scan (zero PNG/KTX2 file reads or decoding) used
    /// on the boot path before full off-thread validation finishes.
    pub(crate) fn stage_dir_metadata(
        override_dir: &Path,
        dump_dir: Option<&Path>,
        allow_missing: bool,
    ) -> Result<StagedTexturePack, TexturePackError> {
        staging::stage_dir_inner(override_dir, dump_dir, None, allow_missing, false, None)
    }

    #[cfg(test)]
    pub(crate) fn stage_dir_with_hook(
        override_dir: &Path,
        dump_dir: Option<&Path>,
        cancel: Option<&AtomicBool>,
        allow_missing: bool,
        on_entry: &mut dyn FnMut(&str),
    ) -> Result<StagedTexturePack, TexturePackError> {
        staging::stage_dir_inner(
            override_dir,
            dump_dir,
            cancel,
            allow_missing,
            true,
            Some(on_entry),
        )
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, hash: &TextureHash) -> Option<&TextureOverrideEntry> {
        self.entries.get(hash)
    }

    pub fn contains(&self, hash: &TextureHash) -> bool {
        self.entries.contains_key(hash)
    }

    /// Read and decode an indexed override file with strict file-size and codec
    /// bounds checking. PNG overrides receive an automatic 2x2 box-filtered
    /// mipmap chain.
    pub fn load_image(
        &self,
        hash: &TextureHash,
    ) -> Option<Result<TextureOverrideImage, TexturePackError>> {
        let entry = self.entries.get(hash)?;
        Some(load_override_entry(entry))
    }
}

fn load_override_entry(
    entry: &TextureOverrideEntry,
) -> Result<TextureOverrideImage, TexturePackError> {
    let meta = fs::metadata(&entry.path).map_err(|source| TexturePackError::Io {
        path: entry.path.clone(),
        source,
    })?;
    if meta.len() > MAX_OVERRIDE_FILE_BYTES {
        return Err(TexturePackError::OverrideFileTooLarge {
            path: entry.path.clone(),
            bytes: meta.len(),
            limit: MAX_OVERRIDE_FILE_BYTES,
        });
    }
    let bytes = fs::read(&entry.path).map_err(|source| TexturePackError::Io {
        path: entry.path.clone(),
        source,
    })?;
    match entry.format {
        TextureOverrideFormat::Png => {
            decode_png(&bytes).map(TextureOverrideImage::from_decoded_with_mipmaps)
        }
        TextureOverrideFormat::Ktx2 => decode_ktx2(&bytes),
    }
}

struct OverrideLoadJob {
    generation: u64,
    hash: TextureHash,
    entry: TextureOverrideEntry,
}

enum CachedLoadEntry {
    Pending,
    Ready(TextureOverrideImage),
    Failed(String),
}

struct LoaderState {
    generation: u64,
    entries: HashMap<TextureHash, CachedLoadEntry>,
    loaded_hashes: HashSet<TextureHash>,
    in_flight: usize,
}

type OnOverrideReadyCallback = Arc<dyn Fn() + Send + Sync + 'static>;

struct LoaderShared {
    state: Mutex<LoaderState>,
    idle_cv: Condvar,
    shutdown: AtomicBool,
    loaded_count: Arc<AtomicUsize>,
    on_ready: RwLock<Option<OnOverrideReadyCallback>>,
}

struct AsyncOverrideLoader {
    sender: Option<mpsc::SyncSender<OverrideLoadJob>>,
    shared: Arc<LoaderShared>,
    worker: Option<JoinHandle<()>>,
}

impl AsyncOverrideLoader {
    fn spawn(
        on_ready: Option<OnOverrideReadyCallback>,
        loaded_count: Arc<AtomicUsize>,
    ) -> std::io::Result<Self> {
        let (sender, receiver) =
            mpsc::sync_channel::<OverrideLoadJob>(OVERRIDE_LOADER_CHANNEL_CAPACITY);
        let shared = Arc::new(LoaderShared {
            state: Mutex::new(LoaderState {
                generation: 0,
                entries: HashMap::new(),
                loaded_hashes: HashSet::new(),
                in_flight: 0,
            }),
            idle_cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            loaded_count,
            on_ready: RwLock::new(on_ready),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("fn64-texture-loader".into())
            .spawn(move || override_loader_loop(receiver, worker_shared))?;
        Ok(Self {
            sender: Some(sender),
            shared,
            worker: Some(worker),
        })
    }

    fn set_on_ready(&self, callback: OnOverrideReadyCallback) {
        *self
            .shared
            .on_ready
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(callback);
    }

    fn sync_generation(&self, generation: u64) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if generation > state.generation {
            state.generation = generation;
            state.entries.clear();
            state.loaded_hashes.clear();
            self.shared.loaded_count.store(0, Ordering::Release);
        }
    }

    fn poll_or_request(
        &self,
        generation: u64,
        hash: TextureHash,
        entry: TextureOverrideEntry,
    ) -> OverrideLoadStatus {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if generation < state.generation {
            return OverrideLoadStatus::Pending;
        }
        if generation > state.generation {
            state.generation = generation;
            state.entries.clear();
            state.loaded_hashes.clear();
            self.shared.loaded_count.store(0, Ordering::Release);
        }
        match state.entries.remove(&hash) {
            Some(CachedLoadEntry::Ready(image)) => return OverrideLoadStatus::Ready(image),
            Some(CachedLoadEntry::Pending) => {
                state.entries.insert(hash, CachedLoadEntry::Pending);
                return OverrideLoadStatus::Pending;
            }
            Some(CachedLoadEntry::Failed(msg)) => {
                state
                    .entries
                    .insert(hash, CachedLoadEntry::Failed(msg.clone()));
                return OverrideLoadStatus::Failed(msg);
            }
            None => {}
        }
        let Some(sender) = &self.sender else {
            return OverrideLoadStatus::Failed("override loader thread closed".into());
        };
        match sender.try_send(OverrideLoadJob {
            generation,
            hash,
            entry,
        }) {
            Ok(()) => {
                state.in_flight += 1;
                state.entries.insert(hash, CachedLoadEntry::Pending);
                OverrideLoadStatus::Pending
            }
            Err(mpsc::TrySendError::Full(_)) => OverrideLoadStatus::Pending,
            Err(mpsc::TrySendError::Disconnected(_)) => {
                OverrideLoadStatus::Failed("override loader thread disconnected".into())
            }
        }
    }

    fn shared(&self) -> Arc<LoaderShared> {
        Arc::clone(&self.shared)
    }
}

impl LoaderShared {
    fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.in_flight > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, res) = self
                .idle_cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next;
            if res.timed_out() && state.in_flight > 0 {
                return false;
            }
        }
        true
    }
}

impl Drop for AsyncOverrideLoader {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            // If `on_override_ready` upgraded `Weak<worker::Shared>` and ended
            // up dropping the last strong reference on the loader thread itself,
            // joining self would deadlock (`EDEADLK`).
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}

fn override_loader_loop(receiver: mpsc::Receiver<OverrideLoadJob>, shared: Arc<LoaderShared>) {
    while let Ok(job) = receiver.recv() {
        if shared.shutdown.load(Ordering::Acquire) {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.in_flight = state.in_flight.saturating_sub(1);
            shared.idle_cv.notify_all();
            break;
        }
        let result = load_override_entry(&job.entry);
        let notify = {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let is_current = state.generation == job.generation;
            if is_current {
                match result {
                    Ok(image) => {
                        state
                            .entries
                            .insert(job.hash, CachedLoadEntry::Ready(image));
                        if state.loaded_hashes.insert(job.hash) {
                            shared
                                .loaded_count
                                .store(state.loaded_hashes.len(), Ordering::Release);
                        }
                    }
                    Err(err) => {
                        state
                            .entries
                            .insert(job.hash, CachedLoadEntry::Failed(err.to_string()));
                    }
                }
            }
            is_current
        };
        if notify {
            let cb = shared
                .on_ready
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(cb) = cb {
                cb();
            }
        }
        // Decrement `in_flight` only after `on_ready` finishes so `wait_idle`
        // guarantees both the cached image and any stamp bump are visible.
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.in_flight = state.in_flight.saturating_sub(1);
        shared.idle_cv.notify_all();
    }
}

/// Live telemetry snapshot for Debug UI and diagnostics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TexturePackStats {
    pub overrides_enabled: bool,
    pub dump_enabled: bool,
    pub indexed_overrides: usize,
    pub dumped_count: u64,
    pub skipped_existing_count: u64,
    pub dropped_full_count: u64,
    pub decode_error_count: u64,
    pub error_count: u64,
    pub dump_dir: Option<PathBuf>,
    pub override_dir: Option<PathBuf>,
}

/// Couples the active index map with its exact generation under a single lock
/// so `poll_or_request_override` cannot read a stale directory's path and pair
/// it with a newer generation bumped by a concurrent folder swap.
struct ActiveIndexState {
    generation: u64,
    index: TexturePackIndex,
}

#[derive(Default)]
struct BootStageState {
    in_flight: usize,
    cancel: Option<Arc<AtomicBool>>,
}

struct TexturePackInner {
    overrides_enabled: AtomicBool,
    dump_enabled: AtomicBool,
    indexed_count: AtomicUsize,
    overrides_generation: AtomicU64,
    dump_generation: AtomicU64,
    /// Monotonic revision bumped whenever `active_report` or
    /// `last_rejected_report` changes, letting UI snapshots avoid cloning
    /// diagnostics on steady-state frames.
    diagnostics_revision: AtomicU64,
    /// Shared with `AsyncOverrideLoader` for lock-free UI telemetry reads.
    loaded_override_count: Arc<AtomicUsize>,
    /// True when `configure()` skipped scanning because `overrides_enabled`
    /// started `false`; triggers background staging on first enable.
    initial_stage_pending: AtomicBool,
    /// Serializes generation commits so an atomic swap (override_dir +
    /// index_state + reports + generation bump) never interleaves with a
    /// concurrent commit, boot-stage validation, or cancellation check.
    commit_lock: Mutex<()>,
    boot_stage: Mutex<BootStageState>,
    boot_stage_cv: Condvar,
    override_dir: RwLock<Option<PathBuf>>,
    dump_dir: RwLock<Option<PathBuf>>,
    index_state: RwLock<ActiveIndexState>,
    active_report: RwLock<Option<TexturePackScanReport>>,
    last_rejected_report: RwLock<Option<TexturePackScanReport>>,
    dumper: Mutex<Option<AsyncTextureDumper>>,
    dumper_metrics: RwLock<Option<Arc<DumperMetrics>>>,
    loader: Mutex<Option<AsyncOverrideLoader>>,
    on_override_ready: RwLock<Option<OnOverrideReadyCallback>>,
}

impl Default for TexturePackInner {
    fn default() -> Self {
        Self {
            overrides_enabled: AtomicBool::new(true),
            dump_enabled: AtomicBool::new(false),
            indexed_count: AtomicUsize::new(0),
            overrides_generation: AtomicU64::new(1),
            dump_generation: AtomicU64::new(1),
            diagnostics_revision: AtomicU64::new(1),
            loaded_override_count: Arc::new(AtomicUsize::new(0)),
            initial_stage_pending: AtomicBool::new(false),
            commit_lock: Mutex::new(()),
            boot_stage: Mutex::new(BootStageState::default()),
            boot_stage_cv: Condvar::new(),
            override_dir: RwLock::new(None),
            dump_dir: RwLock::new(None),
            index_state: RwLock::new(ActiveIndexState {
                generation: 1,
                index: TexturePackIndex::default(),
            }),
            active_report: RwLock::new(None),
            last_rejected_report: RwLock::new(None),
            dumper: Mutex::new(None),
            dumper_metrics: RwLock::new(None),
            loader: Mutex::new(None),
            on_override_ready: RwLock::new(None),
        }
    }
}

/// Thread-safe Presentation-only handle shared between the UI/shell, the
/// presentation worker, and (for 1x debug dumping) `WgpuBackend`.
#[derive(Clone, Default)]
pub struct TexturePackControl(Arc<TexturePackInner>);

impl fmt::Debug for TexturePackControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TexturePackControl")
            .field("overrides_enabled", &self.overrides_enabled())
            .field("dump_enabled", &self.dump_enabled())
            .field("indexed_overrides", &self.indexed_override_count())
            .field("overrides_generation", &self.overrides_generation())
            .field("dump_generation", &self.dump_generation())
            .finish()
    }
}

impl TexturePackControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a callback fired (outside all internal locks) whenever the
    /// background `"fn64-texture-loader"` thread finishes decoding an HD
    /// override so the presentation pipeline can re-render with the new image.
    pub(crate) fn set_on_override_ready(&self, callback: impl Fn() + Send + Sync + 'static) {
        let cb: OnOverrideReadyCallback = Arc::new(callback);
        *self
            .0
            .on_override_ready
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&cb));
        let loader_slot = self
            .0
            .loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(loader) = loader_slot.as_ref() {
            loader.set_on_ready(cb);
        }
    }

    /// Configure override and dump directories without decoding PNG/KTX2
    /// payloads on the caller/boot thread.
    ///
    /// When `config.overrides_enabled` is `false`, skips directory scanning
    /// completely and defers validation until overrides are enabled. When
    /// `true`, runs a zero-decode metadata scan (checking keys, symlink
    /// containment, file sizes, and conflicts) and spawns a background
    /// `"fn64-texture-boot-stage"` validation pass whenever candidate files
    /// exist, enforcing the same blocking-error policy as reload.
    pub fn configure(&self, config: TexturePackConfig) -> Result<usize, TexturePackError> {
        let meta_staged = if config.overrides_enabled {
            Some(TexturePackIndex::stage_dir_metadata(
                &config.override_dir,
                Some(&config.dump_dir),
                true,
            )?)
        } else {
            None
        };

        let mut spawn_boot_validation: Option<(PathBuf, Option<PathBuf>)> = None;
        let count = {
            let _commit_guard = self
                .0
                .commit_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.cancel_boot_stage_locked();

            *self
                .0
                .override_dir
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(config.override_dir.clone());
            *self
                .0
                .dump_dir
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(config.dump_dir.clone());
            self.0
                .overrides_enabled
                .store(config.overrides_enabled, Ordering::Release);
            self.0
                .initial_stage_pending
                .store(!config.overrides_enabled, Ordering::Release);

            // Swap any retiring dumper out before dropping/joining so render-thread
            // enqueues and telemetry never stall on background PNG flush.
            let mut retired_dumper: Option<AsyncTextureDumper> = None;
            let new_metrics = {
                let mut dumper_slot = self
                    .0
                    .dumper
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let same_dir = dumper_slot
                    .as_ref()
                    .is_some_and(|d| d.dump_dir() == config.dump_dir.as_path());
                if !same_dir {
                    retired_dumper = dumper_slot.take();
                }
                if config.dump_enabled && dumper_slot.is_none() {
                    let spawned =
                        AsyncTextureDumper::spawn(config.dump_dir.clone()).map_err(|source| {
                            TexturePackError::Io {
                                path: config.dump_dir.clone(),
                                source,
                            }
                        })?;
                    *dumper_slot = Some(spawned);
                }
                dumper_slot.as_ref().map(|d| d.metrics())
            };
            *self
                .0
                .dumper_metrics
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = new_metrics;
            drop(retired_dumper);

            self.0
                .dump_enabled
                .store(config.dump_enabled, Ordering::Release);

            let (new_index, active_report, rejected_report, count) = match meta_staged {
                None => (TexturePackIndex::default(), None, None, 0),
                Some(staged) if staged.has_blocking_errors() => {
                    (TexturePackIndex::default(), None, Some(staged.report), 0)
                }
                Some(staged) => {
                    let c = staged.index.len();
                    if c > 0 {
                        spawn_boot_validation =
                            Some((config.override_dir.clone(), Some(config.dump_dir.clone())));
                    }
                    (staged.index, Some(staged.report), None, c)
                }
            };

            let next_ov_gen = self.install_index_locked(new_index, count);
            *self
                .0
                .active_report
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = active_report;
            *self
                .0
                .last_rejected_report
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = rejected_report;
            self.0.dump_generation.fetch_add(1, Ordering::AcqRel);
            self.0.diagnostics_revision.fetch_add(1, Ordering::AcqRel);
            if let Some(loader) = self
                .0
                .loader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                loader.sync_generation(next_ov_gen);
            }
            if let Some((dir, dump_dir)) = spawn_boot_validation.take() {
                self.spawn_boot_stage_locked(dir, dump_dir);
            }
            count
        };
        Ok(count)
    }

    fn cancel_boot_stage_locked(&self) {
        let mut bs = self
            .0
            .boot_stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(flag) = bs.cancel.take() {
            flag.store(true, Ordering::Release);
        }
    }

    fn install_index_locked(&self, index: TexturePackIndex, count: usize) -> u64 {
        let mut guard = self
            .0
            .index_state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_ov_gen = self
            .0
            .overrides_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        guard.generation = next_ov_gen;
        guard.index = index;
        self.0.indexed_count.store(count, Ordering::Release);
        next_ov_gen
    }

    fn spawn_boot_stage_locked(&self, dir: PathBuf, dump_dir: Option<PathBuf>) {
        self.spawn_boot_stage_with_hook_locked(dir, dump_dir, None);
    }

    fn spawn_boot_stage_with_hook_locked(
        &self,
        dir: PathBuf,
        dump_dir: Option<PathBuf>,
        on_entry: Option<Box<dyn FnMut(&str) + Send>>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut bs = self
                .0
                .boot_stage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(prev) = bs.cancel.replace(Arc::clone(&cancel)) {
                prev.store(true, Ordering::Release);
            }
            bs.in_flight += 1;
        }
        let control = self.clone();
        if thread::Builder::new()
            .name("fn64-texture-boot-stage".into())
            .spawn(move || {
                control.run_boot_stage(dir, dump_dir, cancel, on_entry);
            })
            .is_err()
        {
            let mut bs = self
                .0
                .boot_stage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            bs.in_flight = bs.in_flight.saturating_sub(1);
            self.0.boot_stage_cv.notify_all();
        }
    }

    fn run_boot_stage(
        &self,
        dir: PathBuf,
        dump_dir: Option<PathBuf>,
        cancel: Arc<AtomicBool>,
        mut on_entry: Option<Box<dyn FnMut(&str) + Send>>,
    ) {
        let result = staging::stage_dir_inner(
            &dir,
            dump_dir.as_deref(),
            Some(&cancel),
            true,
            true,
            on_entry.as_deref_mut().map(|f| f as &mut dyn FnMut(&str)),
        );
        let mut notify_ready = false;
        {
            let _commit_guard = self
                .0
                .commit_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !cancel.load(Ordering::Acquire) {
                match result {
                    Ok(staged) if staged.has_blocking_errors() => {
                        // Enforce the exact same blocking rejection rules as
                        // reload: drop the unvalidated metadata boot index and
                        // surface per-file diagnostics.
                        let next_ov_gen =
                            self.install_index_locked(TexturePackIndex::default(), 0);
                        *self
                            .0
                            .active_report
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        *self
                            .0
                            .last_rejected_report
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(staged.report);
                        self.0.diagnostics_revision.fetch_add(1, Ordering::AcqRel);
                        if let Some(loader) = self
                            .0
                            .loader
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                        {
                            loader.sync_generation(next_ov_gen);
                        }
                        notify_ready = true;
                    }
                    Ok(staged) => {
                        let count = staged.index.len();
                        let index_changed = {
                            let guard = self
                                .0
                                .index_state
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.index.entries != staged.index.entries
                        };
                        if index_changed {
                            let next_ov_gen = self.install_index_locked(staged.index, count);
                            if let Some(loader) = self
                                .0
                                .loader
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .as_ref()
                            {
                                loader.sync_generation(next_ov_gen);
                            }
                            notify_ready = true;
                        }
                        *self
                            .0
                            .active_report
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(staged.report.clone());
                        {
                            let mut rejected = self
                                .0
                                .last_rejected_report
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if rejected
                                .as_ref()
                                .is_some_and(|r| r.pack_dir == staged.report.pack_dir)
                            {
                                *rejected = None;
                            }
                        }
                        self.0.diagnostics_revision.fetch_add(1, Ordering::AcqRel);
                    }
                    Err(TexturePackError::StagingCanceled) => {}
                    Err(_) => {
                        let next_ov_gen =
                            self.install_index_locked(TexturePackIndex::default(), 0);
                        *self
                            .0
                            .active_report
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                        self.0.diagnostics_revision.fetch_add(1, Ordering::AcqRel);
                        if let Some(loader) = self
                            .0
                            .loader
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                        {
                            loader.sync_generation(next_ov_gen);
                        }
                        notify_ready = true;
                    }
                }
            }
        }
        if notify_ready {
            let cb = self
                .0
                .on_override_ready
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(cb) = cb {
                cb();
            }
        }
        let mut bs = self
            .0
            .boot_stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        bs.in_flight = bs.in_flight.saturating_sub(1);
        self.0.boot_stage_cv.notify_all();
    }

    /// Block until any background boot-time validation pass finishes, or
    /// `timeout` elapses. Intended for deterministic tests, never the hot loop.
    pub fn wait_for_boot_staging(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut bs = self
            .0
            .boot_stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while bs.in_flight > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, res) = self
                .0
                .boot_stage_cv
                .wait_timeout(bs, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            bs = next;
            if res.timed_out() && bs.in_flight > 0 {
                return false;
            }
        }
        true
    }

    /// Stage and validate `dir` completely off-lock (no active state is
    /// modified until [`Self::commit_staged`] succeeds).
    pub fn stage_override_dir(
        &self,
        dir: &Path,
        cancel: Option<&AtomicBool>,
        allow_missing: bool,
    ) -> Result<StagedTexturePack, TexturePackError> {
        let dump_dir = self
            .0
            .dump_dir
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        TexturePackIndex::stage_dir(dir, dump_dir.as_deref(), cancel, allow_missing)
    }

    /// Atomically swap in a validated [`StagedTexturePack`], bumping
    /// `overrides_generation` ONLY on success.
    ///
    /// If `staged` contains any blocking integrity or safety failure (malformed
    /// PNG/KTX2, invalid dimensions, oversized file, unreadable file, or unsafe
    /// symlink escape), the previous working generation remains intact and the
    /// rejected scan report is recorded in [`Self::diagnostics`].
    pub fn commit_staged(
        &self,
        staged: StagedTexturePack,
    ) -> Result<TexturePackScanReport, TexturePackError> {
        self.commit_staged_inner(staged, None)
    }

    /// Atomically commit `staged` unless `cancel` is already set.
    ///
    /// Holding `commit_lock` closes the interleaving where a worker checks
    /// `cancel == false`, a caller cancels and supersedes it, and the stale
    /// worker then overwrites the active generation.
    pub fn commit_staged_if_not_canceled(
        &self,
        staged: StagedTexturePack,
        cancel: &AtomicBool,
    ) -> Result<TexturePackScanReport, TexturePackError> {
        self.commit_staged_inner(staged, Some(cancel))
    }

    fn commit_staged_inner(
        &self,
        staged: StagedTexturePack,
        cancel: Option<&AtomicBool>,
    ) -> Result<TexturePackScanReport, TexturePackError> {
        let _commit_guard = self
            .0
            .commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(TexturePackError::StagingCanceled);
        }
        if staged.has_blocking_errors() {
            let count = staged.report.blocking_error_count();
            let summary = staged
                .report
                .invalid
                .iter()
                .find(|item| item.reason.is_blocking())
                .map(|item| format!("{}: {}", item.file_name, item.reason.detail_message()))
                .unwrap_or_else(|| "invalid override file".into());
            *self
                .0
                .last_rejected_report
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(staged.report);
            self.0.diagnostics_revision.fetch_add(1, Ordering::AcqRel);
            return Err(TexturePackError::ValidationRejected { count, summary });
        }

        // Only a successful commit supersedes in-flight or deferred boot staging.
        self.cancel_boot_stage_locked();
        self.0.initial_stage_pending.store(false, Ordering::Release);

        let count = staged.index.len();
        let report = staged.report;
        *self
            .0
            .override_dir
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(report.pack_dir.clone());
        let next_ov_gen = self.install_index_locked(staged.index, count);
        *self
            .0
            .active_report
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(report.clone());
        *self
            .0
            .last_rejected_report
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.0.diagnostics_revision.fetch_add(1, Ordering::AcqRel);
        if let Some(loader) = self
            .0
            .loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            loader.sync_generation(next_ov_gen);
        }
        Ok(report)
    }

    /// Re-scan the configured override directory off-lock and atomically bump
    /// `overrides_generation` ONLY on success, keeping the previous generation
    /// intact if validation or I/O fails.
    pub fn reload_overrides(&self) -> Result<usize, TexturePackError> {
        let dir = self
            .0
            .override_dir
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(dir) = dir else {
            return Ok(0);
        };
        let staged = self.stage_override_dir(&dir, None, true)?;
        let report = self.commit_staged(staged)?;
        Ok(report.matched.len())
    }

    /// Cheap lock-free revision counter bumped whenever diagnostics change.
    pub fn diagnostics_revision(&self) -> u64 {
        self.0.diagnostics_revision.load(Ordering::Acquire)
    }

    /// Cheap lock-free count of overrides decoded in the active generation.
    pub fn loaded_override_count(&self) -> usize {
        self.0.loaded_override_count.load(Ordering::Acquire)
    }

    /// Snapshot active pack scan diagnostics plus any last rejected scan.
    pub fn diagnostics(&self) -> TexturePackDiagnostics {
        TexturePackDiagnostics {
            active_generation: self.overrides_generation(),
            loaded_override_count: self.loaded_override_count(),
            active_report: self
                .0
                .active_report
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            last_rejected_report: self
                .0
                .last_rejected_report
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }

    pub fn set_overrides_enabled(&self, enabled: bool) {
        let _commit_guard = self
            .0
            .commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = self.0.overrides_enabled.swap(enabled, Ordering::AcqRel);
        if prev != enabled {
            let next_ov_gen = {
                let mut guard = self
                    .0
                    .index_state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let next = self
                    .0
                    .overrides_generation
                    .fetch_add(1, Ordering::AcqRel)
                    .wrapping_add(1);
                guard.generation = next;
                next
            };
            if let Some(loader) = self
                .0
                .loader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                loader.sync_generation(next_ov_gen);
            }
            self.0.diagnostics_revision.fetch_add(1, Ordering::AcqRel);
            if enabled && self.0.initial_stage_pending.swap(false, Ordering::AcqRel) {
                let dir = self
                    .0
                    .override_dir
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let dump_dir = self
                    .0
                    .dump_dir
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(dir) = dir {
                    self.spawn_boot_stage_locked(dir, dump_dir);
                }
            }
        }
    }

    pub fn overrides_enabled(&self) -> bool {
        self.0.overrides_enabled.load(Ordering::Acquire)
    }

    /// Toggle Debug-mode asynchronous texture dumping. Spawns the background
    /// dumper thread lazily on first enable. Returns
    /// [`TexturePackError::DumpDirNotConfigured`] if enabled before a dump
    /// directory has been configured.
    ///
    /// Only bumps `dump_generation` (never `overrides_generation`), so toggling
    /// the dumper never evicts uploaded GPU HD textures.
    pub fn set_dump_enabled(&self, enabled: bool) -> Result<(), TexturePackError> {
        if enabled {
            let dump_dir = self
                .0
                .dump_dir
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let Some(dir) = dump_dir else {
                return Err(TexturePackError::DumpDirNotConfigured);
            };
            let new_metrics = {
                let mut dumper_slot = self
                    .0
                    .dumper
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if dumper_slot.is_none() {
                    *dumper_slot = Some(
                        AsyncTextureDumper::spawn(dir.clone())
                            .map_err(|source| TexturePackError::Io { path: dir, source })?,
                    );
                }
                dumper_slot.as_ref().map(|d| d.metrics())
            };
            *self
                .0
                .dumper_metrics
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = new_metrics;
        }
        let prev = self.0.dump_enabled.swap(enabled, Ordering::AcqRel);
        if prev != enabled {
            self.0.dump_generation.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    pub fn dump_enabled(&self) -> bool {
        self.0.dump_enabled.load(Ordering::Acquire)
    }

    pub fn indexed_override_count(&self) -> usize {
        self.0.indexed_count.load(Ordering::Acquire)
    }

    pub fn overrides_generation(&self) -> u64 {
        self.0.overrides_generation.load(Ordering::Acquire)
    }

    pub fn dump_generation(&self) -> u64 {
        self.0.dump_generation.load(Ordering::Acquire)
    }

    /// Fast O(1) gate for the hot render path: false when neither overrides nor
    /// dumping are active.
    pub fn has_active_work(&self) -> bool {
        (self.overrides_enabled() && self.indexed_override_count() > 0) || self.dump_enabled()
    }

    /// Fast check whether an override exists for `hash` while overrides are enabled.
    pub fn contains_override(&self, hash: &TextureHash) -> bool {
        if !self.overrides_enabled() || self.indexed_override_count() == 0 {
            return false;
        }
        self.0
            .index_state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .index
            .contains(hash)
    }

    /// Synchronous helper to load and decode an override image (clones the
    /// index entry and releases the `index_state` read lock before touching disk).
    pub fn load_override(
        &self,
        hash: &TextureHash,
    ) -> Option<Result<TextureOverrideImage, TexturePackError>> {
        if !self.overrides_enabled() || self.indexed_override_count() == 0 {
            return None;
        }
        let entry = self
            .0
            .index_state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .index
            .get(hash)
            .cloned()?;
        Some(load_override_entry(&entry))
    }

    /// Non-blocking poll or background enqueue for an indexed override image.
    ///
    /// Performs zero disk I/O or codec decoding on the caller's thread: if the
    /// image is not yet decoded, it is queued onto `"fn64-texture-loader"` and
    /// [`OverrideLoadStatus::Pending`] is returned so the caller can render the
    /// native texture without stalling the frame.
    ///
    /// Reading `(generation, entry)` from `index_state` under a single read
    /// lock closes the interleaving where a concurrent folder swap replaces the
    /// index and bumps `overrides_generation` between two separate reads, which
    /// would otherwise tag an old directory's path with the new generation.
    pub fn poll_or_request_override(&self, hash: &TextureHash) -> OverrideLoadStatus {
        if !self.overrides_enabled() || self.indexed_override_count() == 0 {
            return OverrideLoadStatus::NotIndexed;
        }
        let (generation, entry) = {
            let guard = self
                .0
                .index_state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.generation, guard.index.get(hash).cloned())
        };
        let Some(entry) = entry else {
            return OverrideLoadStatus::NotIndexed;
        };
        let mut loader_slot = self
            .0
            .loader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if loader_slot.is_none() {
            let cb = self
                .0
                .on_override_ready
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match AsyncOverrideLoader::spawn(cb, Arc::clone(&self.0.loaded_override_count)) {
                Ok(loader) => *loader_slot = Some(loader),
                Err(err) => {
                    return OverrideLoadStatus::Failed(format!(
                        "failed to spawn fn64-texture-loader thread: {err}"
                    ));
                }
            }
        }
        loader_slot
            .as_ref()
            .expect("loader initialized")
            .poll_or_request(generation, *hash, entry)
    }

    /// Block until all in-flight background override decodes finish, or
    /// `timeout` elapses. Intended for deterministic tests, never the hot loop.
    pub fn wait_for_pending_overrides(&self, timeout: Duration) -> bool {
        let shared = {
            let loader_slot = self
                .0
                .loader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loader_slot.as_ref().map(AsyncOverrideLoader::shared)
        };
        shared.is_none_or(|s| s.wait_idle(timeout))
    }

    /// Non-blocking enqueue of an already-decoded texture to the async dumper.
    pub fn enqueue_decoded_for_dump(
        &self,
        hash: TextureHash,
        texture: DecodedTexture,
    ) -> DumpEnqueueStatus {
        if !self.dump_enabled() {
            return DumpEnqueueStatus::Closed;
        }
        let dumper_slot = self
            .0
            .dumper
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dumper_slot.as_ref().map_or(DumpEnqueueStatus::Closed, |d| {
            d.enqueue_decoded(hash, texture)
        })
    }

    /// Non-blocking enqueue of a raw `(TmemGpuProjection, TileBindingParams)`
    /// pair so decoding, hashing, PNG encoding, and writing all run off-thread.
    pub fn enqueue_raw_tile_for_dump(
        &self,
        tmem: &TmemGpuProjection,
        tile: TileBindingParams,
    ) -> DumpEnqueueStatus {
        if !self.dump_enabled() {
            return DumpEnqueueStatus::Closed;
        }
        let dumper_slot = self
            .0
            .dumper
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dumper_slot.as_ref().map_or(DumpEnqueueStatus::Closed, |d| {
            d.enqueue_raw_tile(tmem, tile)
        })
    }

    /// Wait for pending async dump jobs to finish (for tests and clean shutdown).
    pub fn flush_dumps(&self, timeout: Duration) -> bool {
        let dumper_slot = self
            .0
            .dumper
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dumper_slot.as_ref().is_none_or(|d| d.flush(timeout))
    }

    /// Lock-free (with respect to the dumper channel mutex) telemetry snapshot.
    pub fn stats(&self) -> TexturePackStats {
        let dumper_stats = {
            let metrics = self
                .0
                .dumper_metrics
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            metrics.map(|m| m.snapshot()).unwrap_or_default()
        };
        TexturePackStats {
            overrides_enabled: self.overrides_enabled(),
            dump_enabled: self.dump_enabled(),
            indexed_overrides: self.indexed_override_count(),
            dumped_count: dumper_stats.dumped_count,
            skipped_existing_count: dumper_stats.skipped_existing_count,
            dropped_full_count: dumper_stats.dropped_full_count,
            decode_error_count: dumper_stats.decode_error_count,
            error_count: dumper_stats.error_count,
            dump_dir: self
                .0
                .dump_dir
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            override_dir: self
                .0
                .override_dir
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }
}
