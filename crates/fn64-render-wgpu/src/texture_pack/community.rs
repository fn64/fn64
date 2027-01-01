//! Auto-detecting Presentation-only texture pack staging for native fn64
//! folders and MIT-clean-room RT64 `.rtz` / `.zip` / `rt64.json` packs.
//!
//! Strictly `Presentation`-scoped: zero writes to guest RDRAM, zero effect on
//! `SimulationStateDigest`, and lazy off-render-thread streaming for archive
//! and loose-file entries.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::dds_codec::preflight_dds_header;
use super::rice::{
    parse_rice_database_key, parse_rice_texture_filename, RiceImageVariant, RiceTextureKey,
};
use super::staging::{
    is_nested_archive_extension, stage_dir_inner, unsupported_archive_extension, InvalidTextureFile,
    InvalidTextureFileReason, MatchedTextureEntry, StagedTexturePack, TextureFormatConflict,
    TexturePackScanReport,
};
use super::zip_pack::{
    sanitize_zip_member_path, ZipPackArchive, ZipPackLimits, ZIP_METHOD_ZSTD,
};
use super::{
    TextureHash, TextureOverrideEntry, TextureOverrideFormat, TextureOverrideSource,
    TexturePackError, TexturePackIndex, MAX_OVERRIDE_FILE_BYTES, MAX_OVERRIDE_TEXTURE_DIM,
};

const MAX_DIR_WALK_DEPTH: usize = 16;
const MAX_COMMUNITY_PACK_FILES: usize = 65_536;
const MAX_RT64_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 32;
const HEADER_PREFLIGHT_BYTES: usize = 256;
/// Upfront Zstd prefix preflight threshold: small archives (including all test
/// packs) validate every header at staging time; multi-thousand-entry Zstd `.rtz`
/// packs validate Central Directory + `rt64.json` upfront and stream individual
/// texture headers/payloads lazily on `"fn64-texture-loader"` so drop-to-play
/// stays well under 1 second.
const MAX_UPFRONT_ZSTD_PREFLIGHT_ENTRIES: usize = 64;

/// Detected format of a staged texture pack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TexturePackFormat {
    /// Native fn64 `<32-hex-hash>.{ktx2,png}` directory.
    #[default]
    Fn64Native,
    /// RT64 `.rtz` archive (with `rt64.json` and/or RT64 v5 textures).
    Rt64Rtz,
    /// Community `.zip` archive containing `rt64.json`, RT64 v5, or fn64 overrides.
    Rt64Zip,
    /// Loose RT64 folder containing `rt64.json` or RT64 v5 `<16-hex>` textures.
    Rt64Folder,
}

impl TexturePackFormat {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fn64Native => "fn64",
            Self::Rt64Rtz => "RT64 .rtz",
            Self::Rt64Zip => "RT64 .zip",
            Self::Rt64Folder => "RT64 folder",
        }
    }
}

/// Strong lookup key distinguishing native fn64 and MIT RT64 v5 overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OverrideLookupKey {
    Fn64(TextureHash),
    Rt64(u64),
}

impl fmt::Display for OverrideLookupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fn64(hash) => write!(f, "{hash}"),
            Self::Rt64(hash) => write!(f, "{hash:016x}"),
        }
    }
}

/// Channel adjustment applied when loading an unpaired Rice `_rgb` or `_a` file
/// referenced through an RT64 `rt64.json` `autoPath: "rice"` mapping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RiceChannelMode {
    #[default]
    Rgba,
    RgbOnly,
    AlphaOnly,
}

/// Archive extensions directly supported as community texture packs.
pub const SUPPORTED_ARCHIVE_EXTENSIONS: &[&str] = &["zip", "rtz"];

pub fn is_supported_pack_archive_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            SUPPORTED_ARCHIVE_EXTENSIONS
                .iter()
                .any(|s| ext.eq_ignore_ascii_case(s))
        })
}

pub(crate) fn pack_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Texture Pack")
        .to_owned()
}

fn is_canceled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn parse_rt64_hex16(stem: &str) -> Option<u64> {
    if stem.len() != 16 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(stem, 16).ok()
}

fn extension_format(path_str: &str) -> Option<(TextureOverrideFormat, &str)> {
    let (_, ext) = path_str.rsplit_once('.')?;
    if ext.eq_ignore_ascii_case("png") {
        Some((TextureOverrideFormat::Png, ext))
    } else if ext.eq_ignore_ascii_case("ktx2") {
        Some((TextureOverrideFormat::Ktx2, ext))
    } else if ext.eq_ignore_ascii_case("dds") {
        Some((TextureOverrideFormat::Dds, ext))
    } else {
        None
    }
}

/// Fast header-only preflight validating dimensions (`1..=4096`) and codec
/// support without decompressing full pixel payloads.
pub(crate) fn preflight_texture_header(
    format: TextureOverrideFormat,
    prefix: &[u8],
) -> Result<(u32, u32, u32), TexturePackError> {
    match format {
        TextureOverrideFormat::Png => preflight_png_ihdr(prefix),
        TextureOverrideFormat::Dds => {
            let info = preflight_dds_header(prefix)?;
            let mips = if info.mip_count <= 1 {
                32 - info.width.max(info.height).leading_zeros()
            } else {
                info.mip_count
            };
            Ok((info.width, info.height, mips))
        }
        TextureOverrideFormat::Ktx2 => preflight_ktx2_header(prefix),
    }
}

fn preflight_png_ihdr(bytes: &[u8]) -> Result<(u32, u32, u32), TexturePackError> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 33 || bytes[..8] != PNG_SIG {
        return Err(TexturePackError::PngCodec(
            "missing or invalid PNG signature/IHDR".into(),
        ));
    }
    let ihdr_len = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
    if ihdr_len != 13 || &bytes[12..16] != b"IHDR" {
        return Err(TexturePackError::PngCodec(
            "first PNG chunk is not a valid 13-byte IHDR".into(),
        ));
    }
    let stored_crc = u32::from_be_bytes(bytes[29..33].try_into().unwrap());
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&bytes[12..29]);
    if hasher.finalize() != stored_crc {
        return Err(TexturePackError::PngCodec("CRC mismatch in PNG IHDR".into()));
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    let interlace = bytes[28];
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
    if interlace != 0 {
        return Err(TexturePackError::PngCodec(
            "interlaced PNGs are not supported".into(),
        ));
    }
    let mips = 32 - width.max(height).leading_zeros();
    Ok((width, height, mips))
}

fn preflight_ktx2_header(bytes: &[u8]) -> Result<(u32, u32, u32), TexturePackError> {
    const KTX2_ID: [u8; 12] = [
        0xAB, 0x4B, 0x54, 0x58, 0x20, 0x32, 0x30, 0xBB, 0x0D, 0x0A, 0x1A, 0x0A,
    ];
    if bytes.len() < 80 || bytes[..12] != KTX2_ID {
        return Err(TexturePackError::Ktx2Codec(
            "missing or invalid KTX2 identifier/header".into(),
        ));
    }
    let vk_format = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let width = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
    let height = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let depth = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
    let layer_count = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
    let face_count = u32::from_le_bytes(bytes[36..40].try_into().unwrap());
    let raw_levels = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
    let supercomp = u32::from_le_bytes(bytes[44..48].try_into().unwrap());
    if !matches!(vk_format, 37 | 43 | 44 | 50) {
        return Err(TexturePackError::Ktx2Codec(format!(
            "unsupported KTX2 vkFormat {vk_format}"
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
    if depth != 0 || layer_count > 1 || face_count != 1 {
        return Err(TexturePackError::Ktx2Codec(
            "non-2D KTX2 textures are not supported".into(),
        ));
    }
    if !matches!(supercomp, 0 | 3) {
        return Err(TexturePackError::Ktx2Codec(format!(
            "unsupported KTX2 supercompressionScheme {supercomp}"
        )));
    }
    let mips = if raw_levels == 0 {
        32 - width.max(height).leading_zeros()
    } else {
        raw_levels
    };
    Ok((width, height, mips))
}

fn read_file_prefix(path: &Path, max_bytes: usize) -> Result<(Vec<u8>, u64), TexturePackError> {
    let file = File::open(path).map_err(|source| TexturePackError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| TexturePackError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.len() > MAX_OVERRIDE_FILE_BYTES {
        return Err(TexturePackError::OverrideFileTooLarge {
            path: path.to_path_buf(),
            bytes: meta.len(),
            limit: MAX_OVERRIDE_FILE_BYTES,
        });
    }
    let mut buf = Vec::with_capacity(max_bytes.min(meta.len() as usize));
    file.take(max_bytes as u64)
        .read_to_end(&mut buf)
        .map_err(|source| TexturePackError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    Ok((buf, meta.len()))
}

fn map_preflight_error(err: TexturePackError) -> InvalidTextureFileReason {
    match err {
        TexturePackError::InvalidDimensions { width, height } => {
            InvalidTextureFileReason::InvalidDimensions {
                width,
                height,
                max_dim: MAX_OVERRIDE_TEXTURE_DIM,
            }
        }
        TexturePackError::DimensionsExceedLimit {
            width,
            height,
            max_dim,
        } => InvalidTextureFileReason::InvalidDimensions {
            width,
            height,
            max_dim,
        },
        TexturePackError::OverrideFileTooLarge { bytes, limit, .. } => {
            InvalidTextureFileReason::FileTooLarge { bytes, limit }
        }
        TexturePackError::PngCodec(detail)
        | TexturePackError::Ktx2Codec(detail)
        | TexturePackError::DdsCodec(detail)
        | TexturePackError::RiceCodec(detail) => InvalidTextureFileReason::MalformedImage { detail },
        TexturePackError::Io { source, .. } => InvalidTextureFileReason::Unreadable {
            detail: source.to_string(),
        },
        other => InvalidTextureFileReason::MalformedImage {
            detail: other.to_string(),
        },
    }
}

/// Auto-detect and stage a texture pack from a local directory, `.zip`, or `.rtz`.
pub fn stage_pack_path(
    path: &Path,
    dump_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    allow_missing: bool,
) -> Result<StagedTexturePack, TexturePackError> {
    if is_canceled(cancel) {
        return Err(TexturePackError::StagingCanceled);
    }
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if allow_missing {
                return Ok(StagedTexturePack {
                    index: TexturePackIndex::default(),
                    report: TexturePackScanReport {
                        pack_dir: path.to_path_buf(),
                        pack_name: pack_display_name(path),
                        pack_format: TexturePackFormat::Fn64Native,
                        ..Default::default()
                    },
                });
            }
            return Err(TexturePackError::InvalidPackDirectory {
                path: path.to_path_buf(),
                reason: "pack path does not exist".into(),
            });
        }
        Err(source) => {
            return Err(TexturePackError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
        Ok(_) => {}
    }

    let meta = fs::metadata(path).map_err(|source| TexturePackError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.is_file() {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        return match ext.as_deref() {
            Some("rtz") => stage_community_archive(path, TexturePackFormat::Rt64Rtz, cancel),
            Some("zip") => stage_community_archive(path, TexturePackFormat::Rt64Zip, cancel),
            _ => {
                if let Some(unsupported) = unsupported_archive_extension(path) {
                    Err(TexturePackError::UnsupportedArchive {
                        path: path.to_path_buf(),
                        extension: unsupported,
                    })
                } else {
                    Err(TexturePackError::InvalidPackDirectory {
                        path: path.to_path_buf(),
                        reason: "path is not a directory, .zip, or .rtz pack".into(),
                    })
                }
            }
        };
    }
    if !meta.is_dir() {
        return Err(TexturePackError::InvalidPackDirectory {
            path: path.to_path_buf(),
            reason: "path is not a directory or supported archive".into(),
        });
    }

    match detect_directory_pack_format(path, dump_dir, cancel)? {
        TexturePackFormat::Fn64Native => {
            stage_dir_inner(path, dump_dir, cancel, allow_missing, true, None)
        }
        TexturePackFormat::Rt64Folder => {
            stage_community_dir(path, dump_dir, TexturePackFormat::Rt64Folder, cancel)
        }
        _ => unreachable!(),
    }
}

fn detect_directory_pack_format(
    root: &Path,
    dump_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> Result<TexturePackFormat, TexturePackError> {
    let canonical_dump = dump_dir.and_then(|d| fs::canonicalize(d).ok());
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut saw_rt64_or_nested = false;
    let mut visited = 0usize;

    while let Some((dir, depth)) = stack.pop() {
        if is_canceled(cancel) {
            return Err(TexturePackError::StagingCanceled);
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > MAX_COMMUNITY_PACK_FILES {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "__MACOSX" {
                continue;
            }
            let p = entry.path();
            let Ok(sym) = fs::symlink_metadata(&p) else {
                continue;
            };
            if sym.file_type().is_symlink() {
                continue;
            }
            if sym.is_dir() {
                if depth == 0
                    && (name == "dumps"
                        || canonical_dump
                            .as_ref()
                            .is_some_and(|d| fs::canonicalize(&p).ok().as_ref() == Some(d)))
                {
                    continue;
                }
                if depth < MAX_DIR_WALK_DEPTH {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if name.eq_ignore_ascii_case("rt64.json") && depth <= 1 {
                return Ok(TexturePackFormat::Rt64Folder);
            }
            if extension_format(&name).is_some() {
                let stem = Path::new(&name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                if parse_rt64_hex16(stem).is_some()
                    || (depth > 0 && TextureHash::from_str(stem).is_ok())
                {
                    saw_rt64_or_nested = true;
                }
            }
        }
    }

    if saw_rt64_or_nested {
        Ok(TexturePackFormat::Rt64Folder)
    } else {
        Ok(TexturePackFormat::Fn64Native)
    }
}

// ---------------------------------------------------------------------------
// Shared community candidate collector (used by both folders and archives)
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum AssetBacking {
    File(PathBuf),
    Zip {
        archive: Arc<ZipPackArchive>,
        index: usize,
    },
}

#[derive(Clone)]
struct CommunityAsset {
    rel_path: String,
    file_name: String,
    format: TextureOverrideFormat,
    width: u32,
    height: u32,
    mip_levels: u32,
    file_len: u64,
    backing: AssetBacking,
}

impl CommunityAsset {
    fn to_entry(&self, channel_mode: RiceChannelMode) -> TextureOverrideEntry {
        let source = match &self.backing {
            AssetBacking::File(path) => TextureOverrideSource::FilePath(path.clone()),
            AssetBacking::Zip { archive, index } => TextureOverrideSource::ZipMember {
                archive: Arc::clone(archive),
                entry_index: *index,
            },
        };
        let path = match &self.backing {
            AssetBacking::File(path) => path.clone(),
            AssetBacking::Zip { archive, .. } => archive.path().join(&self.rel_path),
        };
        TextureOverrideEntry {
            path,
            format: self.format,
            expected_sha256: None,
            source,
            rice_channel_mode: channel_mode,
        }
    }
}

#[derive(Default)]
struct RiceSlots {
    full: Option<(u8, CommunityAsset)>,
    rgb: Option<(u8, CommunityAsset)>,
    alpha: Option<(u8, CommunityAsset)>,
}

fn rice_slot_priority(format: TextureOverrideFormat, variant: RiceImageVariant) -> u8 {
    let fmt_rank = match format {
        TextureOverrideFormat::Dds => 3,
        TextureOverrideFormat::Ktx2 => 2,
        TextureOverrideFormat::Png => 1,
    };
    let var_rank = match variant {
        RiceImageVariant::All => 30,
        RiceImageVariant::CiByRgba => 20,
        RiceImageVariant::Bare => 10,
        RiceImageVariant::Rgb | RiceImageVariant::Alpha => 0,
    };
    var_rank + fmt_rank
}

impl RiceSlots {
    fn insert(&mut self, variant: RiceImageVariant, asset: CommunityAsset) {
        let prio = rice_slot_priority(asset.format, variant);
        let target = match variant {
            RiceImageVariant::All | RiceImageVariant::CiByRgba | RiceImageVariant::Bare => {
                &mut self.full
            }
            RiceImageVariant::Rgb => &mut self.rgb,
            RiceImageVariant::Alpha => &mut self.alpha,
        };
        match target {
            None => *target = Some((prio, asset)),
            Some((cur_prio, cur_asset)) if prio > *cur_prio => {
                *cur_prio = prio;
                *cur_asset = asset;
            }
            Some(_) => {}
        }
    }

    fn resolve_override(
        &self,
    ) -> Result<Option<(TextureOverrideEntry, String, TextureOverrideFormat, u32, u32, u32, u64)>, InvalidTextureFile>
    {
        if let Some((_, full)) = &self.full {
            return Ok(Some((
                full.to_entry(RiceChannelMode::Rgba),
                full.rel_path.clone(),
                full.format,
                full.width,
                full.height,
                full.mip_levels,
                full.file_len,
            )));
        }
        match (&self.rgb, &self.alpha) {
            (Some((_, rgb)), Some((_, alpha))) => {
                if rgb.width != 0
                    && alpha.width != 0
                    && (rgb.width != alpha.width || rgb.height != alpha.height)
                {
                    return Err(InvalidTextureFile {
                        file_name: format!("{} + {}", rgb.rel_path, alpha.rel_path),
                        reason: InvalidTextureFileReason::MalformedImage {
                            detail: format!(
                                "paired Rice _rgb ({}x{}) and _a ({}x{}) dimensions do not match",
                                rgb.width, rgb.height, alpha.width, alpha.height
                            ),
                        },
                    });
                }
                let combined_name = format!("{} + {}", rgb.rel_path, alpha.file_name);
                let (path, source) = match (&rgb.backing, &alpha.backing) {
                    (AssetBacking::File(rp), AssetBacking::File(ap)) => (
                        rp.clone(),
                        TextureOverrideSource::PairedRiceFiles {
                            rgb_path: rp.clone(),
                            rgb_format: rgb.format,
                            alpha_path: ap.clone(),
                            alpha_format: alpha.format,
                        },
                    ),
                    (
                        AssetBacking::Zip {
                            archive,
                            index: rgb_idx,
                        },
                        AssetBacking::Zip {
                            index: alpha_idx, ..
                        },
                    ) => (
                        archive.path().join(&rgb.rel_path),
                        TextureOverrideSource::PairedRiceZipMembers {
                            archive: Arc::clone(archive),
                            rgb_index: *rgb_idx,
                            rgb_format: rgb.format,
                            alpha_index: *alpha_idx,
                            alpha_format: alpha.format,
                        },
                    ),
                    _ => unreachable!("mixed backing within one pack"),
                };
                let entry = TextureOverrideEntry {
                    path,
                    format: rgb.format,
                    expected_sha256: None,
                    source,
                    rice_channel_mode: RiceChannelMode::Rgba,
                };
                Ok(Some((
                    entry,
                    combined_name,
                    rgb.format,
                    rgb.width,
                    rgb.height,
                    rgb.mip_levels,
                    rgb.file_len.saturating_add(alpha.file_len),
                )))
            }
            (Some((_, rgb)), None) => Ok(Some((
                rgb.to_entry(RiceChannelMode::RgbOnly),
                rgb.rel_path.clone(),
                rgb.format,
                rgb.width,
                rgb.height,
                rgb.mip_levels,
                rgb.file_len,
            ))),
            (None, Some((_, alpha))) => Ok(Some((
                alpha.to_entry(RiceChannelMode::AlphaOnly),
                alpha.rel_path.clone(),
                alpha.format,
                alpha.width,
                alpha.height,
                alpha.mip_levels,
                alpha.file_len,
            ))),
            (None, None) => Ok(None),
        }
    }
}

struct CommunityIndexBuilder {
    fn64_winners: HashMap<TextureHash, (u8, TextureOverrideEntry, MatchedTextureEntry)>,
    rt64_winners: HashMap<u64, (u8, TextureOverrideEntry, MatchedTextureEntry)>,
    invalid: Vec<InvalidTextureFile>,
    conflicts: Vec<TextureFormatConflict>,
}

impl CommunityIndexBuilder {
    fn new() -> Self {
        Self {
            fn64_winners: HashMap::new(),
            rt64_winners: HashMap::new(),
            invalid: Vec::new(),
            conflicts: Vec::new(),
        }
    }

    fn insert_fn64(&mut self, hash: TextureHash, priority: u8, asset: &CommunityAsset) {
        let entry = asset.to_entry(RiceChannelMode::Rgba);
        let matched = MatchedTextureEntry {
            hash,
            key_label: None,
            file_name: asset.rel_path.clone(),
            format: asset.format,
            width: asset.width,
            height: asset.height,
            mip_levels: asset.mip_levels,
            file_len: asset.file_len,
            file_sha256: None,
        };
        match self.fn64_winners.get_mut(&hash) {
            None => {
                self.fn64_winners.insert(hash, (priority, entry, matched));
            }
            Some(existing) if priority > existing.0 => {
                let old_file = existing.2.file_name.clone();
                let old_format = existing.2.format;
                self.conflicts.push(TextureFormatConflict {
                    hash,
                    winner_file: asset.rel_path.clone(),
                    winner_format: asset.format,
                    shadowed_file: old_file,
                    shadowed_format: old_format,
                });
                *existing = (priority, entry, matched);
            }
            Some(existing) => {
                self.conflicts.push(TextureFormatConflict {
                    hash,
                    winner_file: existing.2.file_name.clone(),
                    winner_format: existing.2.format,
                    shadowed_file: asset.rel_path.clone(),
                    shadowed_format: asset.format,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_rt64_entry(
        &mut self,
        rt64_hash: u64,
        priority: u8,
        entry: TextureOverrideEntry,
        file_name: String,
        format: TextureOverrideFormat,
        width: u32,
        height: u32,
        mip_levels: u32,
        file_len: u64,
    ) {
        let synthetic_hash = TextureHash::from_full_sha256(synthetic_key_digest(
            b"rt64",
            &rt64_hash.to_be_bytes(),
        ));
        let matched = MatchedTextureEntry {
            hash: synthetic_hash,
            key_label: Some(format!("{rt64_hash:016x}")),
            file_name,
            format,
            width,
            height,
            mip_levels,
            file_len,
            file_sha256: None,
        };
        match self.rt64_winners.get_mut(&rt64_hash) {
            None => {
                self.rt64_winners
                    .insert(rt64_hash, (priority, entry, matched));
            }
            Some(existing) if priority > existing.0 => {
                *existing = (priority, entry, matched);
            }
            Some(_) => {}
        }
    }

    fn insert_rt64(&mut self, rt64_hash: u64, priority: u8, asset: &CommunityAsset) {
        self.insert_rt64_entry(
            rt64_hash,
            priority,
            asset.to_entry(RiceChannelMode::Rgba),
            asset.rel_path.clone(),
            asset.format,
            asset.width,
            asset.height,
            asset.mip_levels,
            asset.file_len,
        );
    }

    fn finish(mut self, pack_path: PathBuf, pack_format: TexturePackFormat) -> StagedTexturePack {
        let mut entries = HashMap::with_capacity(self.fn64_winners.len());
        let mut rt64_entries = HashMap::with_capacity(self.rt64_winners.len());
        let mut matched = Vec::with_capacity(self.fn64_winners.len() + self.rt64_winners.len());

        for (hash, (_, entry, m)) in self.fn64_winners {
            entries.insert(hash, entry);
            matched.push(m);
        }
        for (rt64_hash, (_, entry, m)) in self.rt64_winners {
            rt64_entries.insert(rt64_hash, entry);
            matched.push(m);
        }

        matched.sort_by(|a, b| a.display_key().cmp(&b.display_key()));
        self.invalid.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        self.conflicts.sort_by(|a, b| {
            a.hash
                .cmp(&b.hash)
                .then_with(|| a.shadowed_file.cmp(&b.shadowed_file))
        });

        let pack_name = pack_display_name(&pack_path);
        StagedTexturePack {
            index: TexturePackIndex {
                entries,
                rt64_entries,
                ready: HashMap::new(),
            },
            report: TexturePackScanReport {
                pack_dir: pack_path,
                pack_name,
                pack_format,
                matched,
                invalid: self.invalid,
                conflicts: self.conflicts,
            },
        }
    }
}

fn synthetic_key_digest(domain: &[u8], payload: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"fn64.community.key.");
    h.update(domain);
    h.update(b"\0");
    h.update(payload);
    h.finalize().into()
}

// ---------------------------------------------------------------------------
// Community folder staging (RT64 `rt64.json` folders & nested fn64/RT64 dirs)
// ---------------------------------------------------------------------------

fn stage_community_dir(
    root: &Path,
    dump_dir: Option<&Path>,
    pack_format: TexturePackFormat,
    cancel: Option<&AtomicBool>,
) -> Result<StagedTexturePack, TexturePackError> {
    let canonical_root = fs::canonicalize(root).map_err(|source| TexturePackError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    let canonical_dump = dump_dir.and_then(|d| fs::canonicalize(d).ok());

    let mut builder = CommunityIndexBuilder::new();
    let mut assets_by_rel: HashMap<String, CommunityAsset> = HashMap::new();
    let mut rt64_json_path: Option<(String, PathBuf)> = None;
    let mut total_files = 0usize;

    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];
    while let Some((dir, rel_prefix, depth)) = stack.pop() {
        if is_canceled(cancel) {
            return Err(TexturePackError::StagingCanceled);
        }
        let read_dir = fs::read_dir(&dir).map_err(|source| TexturePackError::Io {
            path: dir.clone(),
            source,
        })?;
        let mut children = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|source| TexturePackError::Io {
                path: dir.clone(),
                source,
            })?;
            children.push((entry.file_name(), entry.path()));
        }
        children.sort_by(|(a, _), (b, _)| a.cmp(b));

        for (file_name_os, path) in children {
            if is_canceled(cancel) {
                return Err(TexturePackError::StagingCanceled);
            }
            let file_name = file_name_os.to_string_lossy().into_owned();
            let rel_path = if rel_prefix.is_empty() {
                file_name.clone()
            } else {
                format!("{rel_prefix}/{file_name}")
            };

            let mut comps = Path::new(&file_name_os).components();
            if !(matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()) {
                builder.invalid.push(InvalidTextureFile {
                    file_name: rel_path,
                    reason: InvalidTextureFileReason::UnsafePath {
                        detail: "unsafe filename path component".into(),
                    },
                });
                continue;
            }

            let sym_meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(err) => {
                    builder.invalid.push(InvalidTextureFile {
                        file_name: rel_path,
                        reason: InvalidTextureFileReason::Unreadable {
                            detail: err.to_string(),
                        },
                    });
                    continue;
                }
            };

            if sym_meta.file_type().is_symlink() {
                let target = match fs::canonicalize(&path) {
                    Ok(t) => t,
                    Err(err) => {
                        builder.invalid.push(InvalidTextureFile {
                            file_name: rel_path,
                            reason: InvalidTextureFileReason::UnsafePath {
                                detail: format!("broken symlink ({err})"),
                            },
                        });
                        continue;
                    }
                };
                if !target.starts_with(&canonical_root) || target.is_dir() {
                    builder.invalid.push(InvalidTextureFile {
                        file_name: rel_path,
                        reason: InvalidTextureFileReason::UnsafePath {
                            detail: "symlink escapes pack directory or points to directory".into(),
                        },
                    });
                    continue;
                }
            } else if sym_meta.is_dir() {
                if file_name.starts_with('.') || file_name == "__MACOSX" {
                    continue;
                }
                if depth == 0
                    && (file_name == "dumps"
                        || canonical_dump
                            .as_ref()
                            .is_some_and(|d| fs::canonicalize(&path).ok().as_ref() == Some(d)))
                {
                    continue;
                }
                if depth >= MAX_DIR_WALK_DEPTH {
                    builder.invalid.push(InvalidTextureFile {
                        file_name: rel_path,
                        reason: InvalidTextureFileReason::UnsafePath {
                            detail: format!("directory nesting exceeds depth {MAX_DIR_WALK_DEPTH}"),
                        },
                    });
                    continue;
                }
                stack.push((path, rel_path, depth + 1));
                continue;
            } else if !sym_meta.is_file() {
                continue;
            }

            if file_name.starts_with('.') {
                continue;
            }

            total_files += 1;
            if total_files > MAX_COMMUNITY_PACK_FILES {
                return Err(TexturePackError::InvalidPackDirectory {
                    path: root.to_path_buf(),
                    reason: format!(
                        "texture pack file count exceeds safety cap {MAX_COMMUNITY_PACK_FILES}"
                    ),
                });
            }

            if let Some(ext) = is_nested_archive_extension(&path) {
                builder.invalid.push(InvalidTextureFile {
                    file_name: rel_path,
                    reason: InvalidTextureFileReason::UnsupportedArchive { extension: ext },
                });
                continue;
            }

            if file_name.eq_ignore_ascii_case("rt64.json") && depth <= 1 && rt64_json_path.is_none()
            {
                rt64_json_path = Some((rel_prefix.clone(), path));
                continue;
            }

            let Some((format, _)) = extension_format(&file_name) else {
                continue;
            };
            let (prefix, file_len) = match read_file_prefix(&path, HEADER_PREFLIGHT_BYTES) {
                Ok(v) => v,
                Err(err) => {
                    builder.invalid.push(InvalidTextureFile {
                        file_name: rel_path,
                        reason: map_preflight_error(err),
                    });
                    continue;
                }
            };
            if file_len == 0 {
                builder.invalid.push(InvalidTextureFile {
                    file_name: rel_path,
                    reason: InvalidTextureFileReason::MalformedImage {
                        detail: "empty file".into(),
                    },
                });
                continue;
            }
            let (width, height, mip_levels) = match preflight_texture_header(format, &prefix) {
                Ok(dims) => dims,
                Err(err) => {
                    builder.invalid.push(InvalidTextureFile {
                        file_name: rel_path,
                        reason: map_preflight_error(err),
                    });
                    continue;
                }
            };
            let asset = CommunityAsset {
                rel_path: rel_path.clone(),
                file_name,
                format,
                width,
                height,
                mip_levels,
                file_len,
                backing: AssetBacking::File(path),
            };
            assets_by_rel.insert(rel_path.to_ascii_lowercase(), asset);
        }
    }

    let rt64_db = if let Some((base_prefix, json_path)) = rt64_json_path {
        let bytes = read_bounded_json(&json_path)?;
        Some((base_prefix, parse_rt64_pack_json(&bytes)?))
    } else {
        None
    };

    populate_community_builder(&mut builder, &assets_by_rel, rt64_db.as_ref());
    Ok(builder.finish(root.to_path_buf(), pack_format))
}

// ---------------------------------------------------------------------------
// Community archive staging (`.rtz` and `.zip`)
// ---------------------------------------------------------------------------

fn stage_community_archive(
    path: &Path,
    default_format: TexturePackFormat,
    cancel: Option<&AtomicBool>,
) -> Result<StagedTexturePack, TexturePackError> {
    if is_canceled(cancel) {
        return Err(TexturePackError::StagingCanceled);
    }
    let archive = Arc::new(ZipPackArchive::open(path, ZipPackLimits::default())?);
    let mut builder = CommunityIndexBuilder::new();
    let mut assets_by_rel: HashMap<String, CommunityAsset> = HashMap::new();
    let mut rt64_json_entry: Option<(String, usize)> = None;

    let zstd_texture_count = archive
        .entries()
        .iter()
        .filter(|e| {
            !e.is_dir
                && e.compression_method == ZIP_METHOD_ZSTD
                && extension_format(e.name.rsplit('/').next().unwrap_or(&e.name)).is_some()
        })
        .count();
    let preflight_zstd_upfront = zstd_texture_count <= MAX_UPFRONT_ZSTD_PREFLIGHT_ENTRIES;
    let mut shared_file = archive.open_file_handle()?;

    for (index, entry) in archive.entries().iter().enumerate() {
        if is_canceled(cancel) {
            return Err(TexturePackError::StagingCanceled);
        }
        if entry.is_dir {
            continue;
        }
        let lower = entry.name.to_ascii_lowercase();
        if lower.starts_with("__macosx/") {
            continue;
        }
        let file_name = entry.name.rsplit('/').next().unwrap_or(&entry.name);
        if file_name.starts_with('.') {
            continue;
        }
        let rel_prefix = match entry.name.rsplit_once('/') {
            Some((prefix, _)) => prefix.to_owned(),
            None => String::new(),
        };
        let depth = if rel_prefix.is_empty() {
            0
        } else {
            rel_prefix.split('/').count()
        };

        if file_name.eq_ignore_ascii_case("rt64.json") && depth <= 1 && rt64_json_entry.is_none() {
            rt64_json_entry = Some((rel_prefix, index));
            continue;
        }

        let Some((format, _)) = extension_format(file_name) else {
            continue;
        };
        if entry.uncompressed_size == 0 {
            builder.invalid.push(InvalidTextureFile {
                file_name: entry.name.clone(),
                reason: InvalidTextureFileReason::MalformedImage {
                    detail: "empty texture entry in archive".into(),
                },
            });
            continue;
        }
        if entry.uncompressed_size > MAX_OVERRIDE_FILE_BYTES {
            builder.invalid.push(InvalidTextureFile {
                file_name: entry.name.clone(),
                reason: InvalidTextureFileReason::FileTooLarge {
                    bytes: entry.uncompressed_size,
                    limit: MAX_OVERRIDE_FILE_BYTES,
                },
            });
            continue;
        }

        let (width, height, mip_levels) = if entry.compression_method == ZIP_METHOD_ZSTD
            && !preflight_zstd_upfront
        {
            // Large Zstd `.rtz` packs validate Central Directory + `rt64.json`
            // upfront and validate/decode individual textures lazily off the
            // render thread on `"fn64-texture-loader"`.
            (0, 0, 0)
        } else {
            let prefix = match archive.read_entry_prefix_with_file(
                &mut shared_file,
                index,
                HEADER_PREFLIGHT_BYTES,
            ) {
                Ok(p) => p,
                Err(err) => {
                    builder.invalid.push(InvalidTextureFile {
                        file_name: entry.name.clone(),
                        reason: map_preflight_error(err),
                    });
                    continue;
                }
            };
            match preflight_texture_header(format, &prefix) {
                Ok(dims) => dims,
                Err(err) => {
                    builder.invalid.push(InvalidTextureFile {
                        file_name: entry.name.clone(),
                        reason: map_preflight_error(err),
                    });
                    continue;
                }
            }
        };
        let asset = CommunityAsset {
            rel_path: entry.name.clone(),
            file_name: file_name.to_owned(),
            format,
            width,
            height,
            mip_levels,
            file_len: entry.uncompressed_size,
            backing: AssetBacking::Zip {
                archive: Arc::clone(&archive),
                index,
            },
        };
        assets_by_rel.insert(lower, asset);
    }

    let rt64_db = if let Some((base_prefix, json_idx)) = rt64_json_entry {
        let entry = &archive.entries()[json_idx];
        if entry.uncompressed_size > MAX_RT64_JSON_BYTES as u64 {
            return Err(TexturePackError::ZipArchive(format!(
                "rt64.json size {} exceeds {MAX_RT64_JSON_BYTES}-byte cap",
                entry.uncompressed_size
            )));
        }
        let bytes = archive.read_entry_bytes(json_idx)?;
        Some((base_prefix, parse_rt64_pack_json(&bytes)?))
    } else {
        None
    };

    let pack_format = if default_format == TexturePackFormat::Rt64Rtz {
        TexturePackFormat::Rt64Rtz
    } else {
        TexturePackFormat::Rt64Zip
    };

    populate_community_builder(&mut builder, &assets_by_rel, rt64_db.as_ref());
    Ok(builder.finish(path.to_path_buf(), pack_format))
}

fn populate_community_builder(
    builder: &mut CommunityIndexBuilder,
    assets_by_rel: &HashMap<String, CommunityAsset>,
    rt64_db: Option<&(String, Rt64PackJson)>,
) {
    // Build auxiliary lookup tables in deterministic sorted order:
    // - Rice filename key -> RiceSlots (used ONLY to satisfy RT64 `rt64.json`
    //   `autoPath: "rice"` empty-path joins into verified MIT RT64 v5 keys).
    // - 16-hex stem -> CommunityAsset (for RT64 `autoPath: "rt64"` and
    //   standalone `<16-hex>.{dds,ktx2,png}` files).
    let mut sorted_keys: Vec<&String> = assets_by_rel.keys().collect();
    sorted_keys.sort();

    let mut rice_slots_by_key: HashMap<RiceTextureKey, RiceSlots> = HashMap::new();
    let mut rt64_auto_by_hash: HashMap<u64, (u8, &CommunityAsset)> = HashMap::new();

    for key_lower in &sorted_keys {
        let asset = &assets_by_rel[*key_lower];
        if let Some(parsed) = parse_rice_texture_filename(&asset.file_name) {
            rice_slots_by_key
                .entry(parsed.key)
                .or_default()
                .insert(parsed.variant, asset.clone());
            continue;
        }
        let stem = Path::new(&asset.file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if let Ok(fn64_hash) = TextureHash::from_str(&stem.to_ascii_lowercase()) {
            let prio = match asset.format {
                TextureOverrideFormat::Ktx2 => 4,
                TextureOverrideFormat::Dds => 3,
                TextureOverrideFormat::Png => 2,
            };
            builder.insert_fn64(fn64_hash, prio, asset);
            continue;
        }
        if let Some(rt64_hash) = parse_rt64_hex16(stem) {
            let prio = match asset.format {
                TextureOverrideFormat::Dds => 30,
                TextureOverrideFormat::Ktx2 => 20,
                TextureOverrideFormat::Png => 10,
            };
            match rt64_auto_by_hash.get_mut(&rt64_hash) {
                None => {
                    rt64_auto_by_hash.insert(rt64_hash, (prio, asset));
                }
                Some(existing) if prio > existing.0 => {
                    *existing = (prio, asset);
                }
                Some(_) => {}
            }
        }
    }

    // 1. Resolve `rt64.json` texture rows into verified MIT RT64 v5 keys.
    if let Some((base_prefix, db)) = rt64_db {
        for row in &db.textures {
            let Some(rt64_hash) = row.rt64_hash else {
                continue;
            };
            let explicit_path = row.path.as_deref().filter(|p| !p.is_empty());
            if let Some(raw_path) = explicit_path {
                if let Some(asset) = resolve_rt64_asset_path(assets_by_rel, base_prefix, raw_path) {
                    builder.insert_rt64(rt64_hash, 100, asset);
                    continue;
                }
            }
            // Empty/missing `path` (or explicit path fallback): resolve via `autoPath`.
            match db.auto_path {
                Rt64AutoPath::Rice => {
                    if let Some(rice_key) = row.rice_key {
                        let slot = rice_slots_by_key.get(&rice_key).or_else(|| {
                            rice_key
                                .pal_crc
                                .and_then(|_| rice_slots_by_key.get(&rice_key.without_palette()))
                        });
                        if let Some(slot) = slot {
                            match slot.resolve_override() {
                                Ok(Some((entry, name, fmt, w, h, mips, len))) => {
                                    builder.insert_rt64_entry(
                                        rt64_hash, 90, entry, name, fmt, w, h, mips, len,
                                    );
                                }
                                Ok(None) => {}
                                Err(bad) => builder.invalid.push(bad),
                            }
                        }
                    }
                }
                Rt64AutoPath::Rt64 => {
                    if let Some(&(_, asset)) = rt64_auto_by_hash.get(&rt64_hash) {
                        builder.insert_rt64(rt64_hash, 90, asset);
                    }
                }
            }
        }
    }

    // 2. Also index any standalone `<16-hex>.{dds,ktx2,png}` RT64 v5 assets.
    for (rt64_hash, (prio, asset)) in rt64_auto_by_hash {
        builder.insert_rt64(rt64_hash, prio, asset);
    }
}

fn resolve_rt64_asset_path<'a>(
    assets_by_rel: &'a HashMap<String, CommunityAsset>,
    base_prefix: &str,
    raw_path: &str,
) -> Option<&'a CommunityAsset> {
    let (clean, is_dir) = sanitize_zip_member_path(raw_path).ok()?;
    if is_dir {
        return None;
    }
    let full = if base_prefix.is_empty() {
        clean
    } else {
        format!("{base_prefix}/{clean}")
    };
    let full_lower = full.to_ascii_lowercase();
    if let Some(exact) = assets_by_rel.get(&full_lower) {
        return Some(exact);
    }
    // RT64 packs frequently list `.png` (or extensionless stems) in `rt64.json`
    // while shipping `.dds` (or `.ktx2` / `.png`) inside `.rtz`. Strip any known
    // texture extension and probe `.dds`, `.ktx2`, `.png` deterministically.
    let stem = full_lower
        .strip_suffix(".png")
        .or_else(|| full_lower.strip_suffix(".dds"))
        .or_else(|| full_lower.strip_suffix(".ktx2"))
        .unwrap_or(&full_lower);
    for ext in [".dds", ".ktx2", ".png"] {
        let candidate = format!("{stem}{ext}");
        if let Some(found) = assets_by_rel.get(&candidate) {
            return Some(found);
        }
    }
    None
}

fn read_bounded_json(path: &Path) -> Result<Vec<u8>, TexturePackError> {
    let file = File::open(path).map_err(|source| TexturePackError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| TexturePackError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.len() as usize > MAX_RT64_JSON_BYTES {
        return Err(TexturePackError::OverrideFileTooLarge {
            path: path.to_path_buf(),
            bytes: meta.len(),
            limit: MAX_RT64_JSON_BYTES as u64,
        });
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_RT64_JSON_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| TexturePackError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() > MAX_RT64_JSON_BYTES {
        return Err(TexturePackError::OverrideFileTooLarge {
            path: path.to_path_buf(),
            bytes: bytes.len() as u64,
            limit: MAX_RT64_JSON_BYTES as u64,
        });
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// O(n) zero-dependency strict JSON parser for RT64 `rt64.json`
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rt64AutoPath {
    Rt64,
    Rice,
}

struct Rt64PackJson {
    auto_path: Rt64AutoPath,
    textures: Vec<Rt64PackTextureRow>,
}

struct Rt64PackTextureRow {
    rt64_hash: Option<u64>,
    rice_key: Option<RiceTextureKey>,
    path: Option<String>,
}

#[derive(Debug)]
enum MiniJson {
    Null,
    Bool,
    Number,
    Str(String),
    Array(Vec<MiniJson>),
    Object(Vec<(String, MiniJson)>),
}

impl MiniJson {
    fn as_object(&self) -> Option<&[(String, MiniJson)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&MiniJson> {
        self.as_object()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

struct JsonCursor<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonCursor<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self) -> Result<MiniJson, TexturePackError> {
        self.skip_ws();
        let &b = self.bytes.get(self.pos).ok_or_else(|| {
            TexturePackError::ZipArchive("unexpected EOF in rt64.json".into())
        })?;
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(MiniJson::Str),
            b't' => self.expect_lit(b"true").map(|()| MiniJson::Bool),
            b'f' => self.expect_lit(b"false").map(|()| MiniJson::Bool),
            b'n' => self.expect_lit(b"null").map(|()| MiniJson::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(TexturePackError::ZipArchive(format!(
                "unexpected byte {other:#04x} in rt64.json at offset {}",
                self.pos
            ))),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), TexturePackError> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(TexturePackError::ZipArchive(format!(
                "invalid literal in rt64.json at offset {}",
                self.pos
            )))
        }
    }

    fn parse_number(&mut self) -> Result<MiniJson, TexturePackError> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if self.pos == start {
            return Err(TexturePackError::ZipArchive(
                "invalid number in rt64.json".into(),
            ));
        }
        Ok(MiniJson::Number)
    }

    fn parse_string(&mut self) -> Result<String, TexturePackError> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(TexturePackError::ZipArchive(
                "expected '\"' in rt64.json".into(),
            ));
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    if chunk_start < self.pos {
                        out.push_str(&self.text[chunk_start..self.pos]);
                    }
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    if chunk_start < self.pos {
                        out.push_str(&self.text[chunk_start..self.pos]);
                    }
                    self.pos += 1;
                    let &esc = self.bytes.get(self.pos).ok_or_else(|| {
                        TexturePackError::ZipArchive("unterminated escape in rt64.json".into())
                    })?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err(TexturePackError::ZipArchive(
                                    "truncated \\u escape in rt64.json".into(),
                                ));
                            }
                            let hex = self.text.get(self.pos..self.pos + 4).ok_or_else(|| {
                                TexturePackError::ZipArchive(
                                    "invalid \\u escape in rt64.json".into(),
                                )
                            })?;
                            let code = u16::from_str_radix(hex, 16).map_err(|_| {
                                TexturePackError::ZipArchive(
                                    "invalid \\u hex in rt64.json".into(),
                                )
                            })?;
                            self.pos += 4;
                            if let Some(ch) = char::from_u32(u32::from(code)) {
                                out.push(ch);
                            }
                        }
                        _ => {
                            return Err(TexturePackError::ZipArchive(
                                "invalid string escape in rt64.json".into(),
                            ));
                        }
                    }
                    chunk_start = self.pos;
                }
                0..=0x1F => {
                    return Err(TexturePackError::ZipArchive(
                        "unescaped control character in rt64.json".into(),
                    ));
                }
                _ => {
                    // `self.text` is already validated UTF-8 once upfront, so
                    // multi-byte UTF-8 sequences copy in O(1) slice chunks.
                    self.pos += 1;
                }
            }
        }
        Err(TexturePackError::ZipArchive(
            "unterminated string in rt64.json".into(),
        ))
    }

    fn parse_array(&mut self) -> Result<MiniJson, TexturePackError> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(TexturePackError::ZipArchive(
                "rt64.json nesting depth limit exceeded".into(),
            ));
        }
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(MiniJson::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => {
                    self.pos += 1;
                }
                Some(&b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(MiniJson::Array(items));
                }
                _ => {
                    return Err(TexturePackError::ZipArchive(
                        "expected ',' or ']' in rt64.json array".into(),
                    ));
                }
            }
        }
    }

    fn parse_object(&mut self) -> Result<MiniJson, TexturePackError> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(TexturePackError::ZipArchive(
                "rt64.json nesting depth limit exceeded".into(),
            ));
        }
        self.pos += 1;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(MiniJson::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(TexturePackError::ZipArchive(
                    "expected ':' in rt64.json object".into(),
                ));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            entries.push((key, val));
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => {
                    self.pos += 1;
                }
                Some(&b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(MiniJson::Object(entries));
                }
                _ => {
                    return Err(TexturePackError::ZipArchive(
                        "expected ',' or '}' in rt64.json object".into(),
                    ));
                }
            }
        }
    }
}

fn parse_rt64_pack_json(bytes: &[u8]) -> Result<Rt64PackJson, TexturePackError> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let text = std::str::from_utf8(bytes)
        .map_err(|_| TexturePackError::ZipArchive("invalid UTF-8 in rt64.json".into()))?;
    let mut cursor = JsonCursor {
        text,
        bytes,
        pos: 0,
        depth: 0,
    };
    let root = cursor.parse_value()?;
    cursor.skip_ws();
    if cursor.pos != bytes.len() {
        return Err(TexturePackError::ZipArchive(
            "trailing non-whitespace content in rt64.json".into(),
        ));
    }
    if root.as_object().is_none() {
        return Err(TexturePackError::ZipArchive(
            "rt64.json root must be a JSON object".into(),
        ));
    }

    let auto_path = match root
        .get("configuration")
        .and_then(|c| c.get("autoPath"))
        .and_then(MiniJson::as_str)
    {
        Some(s) if s.eq_ignore_ascii_case("rice") => Rt64AutoPath::Rice,
        _ => Rt64AutoPath::Rt64,
    };

    let mut textures = Vec::new();
    if let Some(MiniJson::Array(arr)) = root.get("textures") {
        for item in arr {
            let Some(hashes) = item.get("hashes") else {
                continue;
            };
            let rt64_hash = hashes
                .get("rt64")
                .and_then(MiniJson::as_str)
                .and_then(parse_rt64_hex16);
            let rice_key = hashes
                .get("rice")
                .and_then(MiniJson::as_str)
                .and_then(|raw| parse_rice_database_key(raw).ok());
            let path = item.get("path").and_then(MiniJson::as_str).map(str::to_owned);
            if rt64_hash.is_some() {
                textures.push(Rt64PackTextureRow {
                    rt64_hash,
                    rice_key,
                    path,
                });
            }
        }
    }

    Ok(Rt64PackJson {
        auto_path,
        textures,
    })
}
