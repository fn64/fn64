//! Off-thread texture pack staging, validation, diagnostics, and conflict
//! resolution for local directories of fn64-keyed PNG/KTX2 overrides.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};

use super::community::{pack_display_name, TexturePackFormat};
use super::ktx2_codec::decode_ktx2;
use super::png_codec::decode_png;
use super::{
    read_file_bounded_override, sha256_bytes, TextureHash, TextureOverrideEntry,
    TextureOverrideFormat, TextureOverrideSource, TexturePackError, TexturePackIndex,
    MAX_OVERRIDE_FILE_BYTES, MAX_OVERRIDE_TEXTURE_DIM,
};

/// Archive extensions explicitly recognized as unsupported for direct loading.
/// (`.zip` and `.rtz` are supported community pack archives via `community.rs`.)
pub const UNSUPPORTED_ARCHIVE_EXTENSIONS: &[&str] =
    &["htc", "hts", "nrm", "7z", "rar", "tar", "gz"];

/// Archive extensions that are never auto-extracted when found nested inside a
/// loose pack directory.
const NESTED_ARCHIVE_EXTENSIONS: &[&str] =
    &["zip", "rtz", "htc", "hts", "nrm", "7z", "rar", "tar", "gz"];

/// Return the lowercase archive extension if `path` looks like an unsupported
/// archive container rather than a local directory or supported `.zip`/`.rtz` pack.
pub fn unsupported_archive_extension(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    UNSUPPORTED_ARCHIVE_EXTENSIONS
        .contains(&ext.as_str())
        .then_some(ext)
}

pub(crate) fn is_nested_archive_extension(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    NESTED_ARCHIVE_EXTENSIONS
        .contains(&ext.as_str())
        .then_some(ext)
}

/// Specific per-file diagnostic reason explaining why a file inside a pack
/// directory could not be indexed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidTextureFileReason {
    /// Filename stem is not a 32-character lowercase hex fn64 texture hash.
    InvalidKey { stem: String },
    /// Archive container inside the folder (extraction is not supported).
    UnsupportedArchive { extension: String },
    /// Decoded image dimensions are zero or exceed `MAX_OVERRIDE_TEXTURE_DIM`.
    InvalidDimensions {
        width: u32,
        height: u32,
        max_dim: u32,
    },
    /// File size exceeds `MAX_OVERRIDE_FILE_BYTES`.
    FileTooLarge { bytes: u64, limit: u64 },
    /// PNG or KTX2 data is corrupted, truncated, or uses an unsupported format.
    MalformedImage { detail: String },
    /// Filesystem metadata or contents could not be read.
    Unreadable { detail: String },
    /// Symlink escapes the pack directory, is broken, targets a directory, or
    /// contains unsafe path components.
    UnsafePath { detail: String },
}

impl InvalidTextureFileReason {
    pub const fn category(&self) -> &'static str {
        match self {
            Self::InvalidKey { .. } => "bad key",
            Self::UnsupportedArchive { .. } => "unsupported archive",
            Self::InvalidDimensions { .. } => "bad dimensions",
            Self::FileTooLarge { .. } => "file too large",
            Self::MalformedImage { .. } => "malformed image",
            Self::Unreadable { .. } => "unreadable",
            Self::UnsafePath { .. } => "unsafe path",
        }
    }

    pub fn detail_message(&self) -> String {
        match self {
            Self::InvalidKey { stem } => {
                format!("expected 32 lowercase hex digits, got {stem:?}")
            }
            Self::UnsupportedArchive { extension } => {
                format!(".{extension} archives are not extracted; unpack PNG/KTX2 files")
            }
            Self::InvalidDimensions {
                width,
                height,
                max_dim,
            } => format!("{width}x{height} outside 1..={max_dim}"),
            Self::FileTooLarge { bytes, limit } => {
                format!("{bytes} bytes exceeds {limit} byte limit")
            }
            Self::MalformedImage { detail } => detail.clone(),
            Self::Unreadable { detail } => detail.clone(),
            Self::UnsafePath { detail } => detail.clone(),
        }
    }

    /// Blocking integrity or safety failures abort staged generation swaps so
    /// the previously active working pack stays intact.
    pub const fn is_blocking(&self) -> bool {
        matches!(
            self,
            Self::InvalidDimensions { .. }
                | Self::FileTooLarge { .. }
                | Self::MalformedImage { .. }
                | Self::Unreadable { .. }
                | Self::UnsafePath { .. }
        )
    }
}

/// Validated override entry recorded in a staged scan preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedTextureEntry {
    pub hash: TextureHash,
    /// Human-readable community key (`<8hex>#<fmt>#<siz>[#<8hex>]` for Rice,
    /// `<16hex>` for RT64), or `None` for native fn64 `hash`.
    pub key_label: Option<String>,
    pub file_name: String,
    pub format: TextureOverrideFormat,
    pub width: u32,
    pub height: u32,
    pub mip_levels: u32,
    pub file_len: u64,
    pub file_sha256: Option<[u8; 32]>,
}

impl MatchedTextureEntry {
    pub fn display_key(&self) -> String {
        self.key_label
            .clone()
            .unwrap_or_else(|| self.hash.to_hex())
    }
}

/// Invalid file recorded in a staged scan preview with its diagnostic reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidTextureFile {
    pub file_name: String,
    pub reason: InvalidTextureFileReason,
}

/// Deterministic conflict when multiple valid files in a pack target the same
/// `TextureHash` (for example, `.ktx2` shadowing `.png`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureFormatConflict {
    pub hash: TextureHash,
    pub winner_file: String,
    pub winner_format: TextureOverrideFormat,
    pub shadowed_file: String,
    pub shadowed_format: TextureOverrideFormat,
}

/// Complete deterministic preview of a scanned local or community texture pack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TexturePackScanReport {
    pub pack_dir: PathBuf,
    pub pack_name: String,
    pub pack_format: TexturePackFormat,
    pub matched: Vec<MatchedTextureEntry>,
    pub invalid: Vec<InvalidTextureFile>,
    pub conflicts: Vec<TextureFormatConflict>,
}

impl TexturePackScanReport {
    pub fn has_blocking_errors(&self) -> bool {
        self.invalid.iter().any(|item| item.reason.is_blocking())
    }

    pub fn blocking_error_count(&self) -> usize {
        self.invalid
            .iter()
            .filter(|item| item.reason.is_blocking())
            .count()
    }
}

/// Pre-validated texture override entry bound to immutable shared bytes or a
/// digest-pinned private file, ready to assemble into a [`StagedTexturePack`]
/// without re-scanning mutable external directories.
#[derive(Clone, Debug)]
pub struct VerifiedTexturePackEntry {
    pub hash: TextureHash,
    pub file_name: String,
    pub path: PathBuf,
    pub format: TextureOverrideFormat,
    pub width: u32,
    pub height: u32,
    pub mip_levels: u32,
    pub source: TextureOverrideSource,
}

/// Off-thread validated texture pack ready for an atomic generation swap.
#[derive(Clone, Debug)]
pub struct StagedTexturePack {
    pub(super) index: TexturePackIndex,
    pub(super) report: TexturePackScanReport,
}

impl StagedTexturePack {
    /// Construct a validated [`StagedTexturePack`] from content-addressed,
    /// pre-verified entries (rejecting duplicate hashes).
    pub fn from_verified_entries(
        pack_dir: PathBuf,
        entries: Vec<VerifiedTexturePackEntry>,
    ) -> Result<Self, TexturePackError> {
        let mut index_entries = HashMap::with_capacity(entries.len());
        let mut matched = Vec::with_capacity(entries.len());
        for item in entries {
            if index_entries.contains_key(&item.hash) {
                return Err(TexturePackError::ValidationRejected {
                    count: 1,
                    summary: format!("duplicate texture hash {} in verified pack", item.hash),
                });
            }
            let (file_len, file_sha256) = match &item.source {
                TextureOverrideSource::ImmutableBytes { bytes, sha256 } => {
                    (bytes.len() as u64, Some(*sha256))
                }
                TextureOverrideSource::VerifiedFile {
                    expected_len,
                    expected_sha256,
                    ..
                } => (*expected_len, Some(*expected_sha256)),
                TextureOverrideSource::FilePath(_)
                | TextureOverrideSource::ZipMember { .. }
                | TextureOverrideSource::PairedRiceFiles { .. }
                | TextureOverrideSource::PairedRiceZipMembers { .. } => (0, None),
            };
            index_entries.insert(
                item.hash,
                TextureOverrideEntry {
                    path: item.path,
                    format: item.format,
                    expected_sha256: file_sha256,
                    source: item.source,
                    rice_channel_mode: super::community::RiceChannelMode::Rgba,
                },
            );
            matched.push(MatchedTextureEntry {
                hash: item.hash,
                key_label: None,
                file_name: item.file_name,
                format: item.format,
                width: item.width,
                height: item.height,
                mip_levels: item.mip_levels,
                file_len,
                file_sha256,
            });
        }
        matched.sort_by(|a, b| a.hash.cmp(&b.hash));
        let pack_name = pack_display_name(&pack_dir);
        Ok(Self {
            index: TexturePackIndex {
                entries: index_entries,
                ..Default::default()
            },
            report: TexturePackScanReport {
                pack_dir,
                pack_name,
                pack_format: TexturePackFormat::Fn64Native,
                matched,
                invalid: Vec::new(),
                conflicts: Vec::new(),
            },
        })
    }

    pub fn report(&self) -> &TexturePackScanReport {
        &self.report
    }

    pub fn matched_count(&self) -> usize {
        self.index.len()
    }

    pub fn has_blocking_errors(&self) -> bool {
        self.report.has_blocking_errors()
    }
}

/// Live diagnostics snapshot for the active pack generation plus any most
/// recent rejected staged reload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TexturePackDiagnostics {
    pub active_generation: u64,
    pub loaded_override_count: usize,
    pub active_report: Option<TexturePackScanReport>,
    pub last_rejected_report: Option<TexturePackScanReport>,
}

fn is_canceled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn format_priority(format: TextureOverrideFormat, ext_raw: &str) -> u8 {
    let lowercase = ext_raw == ext_raw.to_ascii_lowercase();
    match (format, lowercase) {
        (TextureOverrideFormat::Ktx2, true) => 6,
        (TextureOverrideFormat::Ktx2, false) => 5,
        (TextureOverrideFormat::Dds, true) => 4,
        (TextureOverrideFormat::Dds, false) => 3,
        (TextureOverrideFormat::Png, true) => 2,
        (TextureOverrideFormat::Png, false) => 1,
    }
}

fn has_single_normal_component(name: &std::ffi::OsStr) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

pub(super) fn stage_dir_inner(
    override_dir: &Path,
    dump_dir: Option<&Path>,
    cancel: Option<&AtomicBool>,
    allow_missing: bool,
    decode_contents: bool,
    mut on_entry: Option<&mut dyn FnMut(&str)>,
) -> Result<StagedTexturePack, TexturePackError> {
    if is_canceled(cancel) {
        return Err(TexturePackError::StagingCanceled);
    }

    match fs::symlink_metadata(override_dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if allow_missing {
                return Ok(StagedTexturePack {
                    index: TexturePackIndex::default(),
                    report: TexturePackScanReport {
                        pack_dir: override_dir.to_path_buf(),
                        pack_name: pack_display_name(override_dir),
                        pack_format: TexturePackFormat::Fn64Native,
                        ..Default::default()
                    },
                });
            }
            return Err(TexturePackError::InvalidPackDirectory {
                path: override_dir.to_path_buf(),
                reason: "directory does not exist".into(),
            });
        }
        Err(source) => {
            return Err(TexturePackError::Io {
                path: override_dir.to_path_buf(),
                source,
            });
        }
        Ok(_) => {
            let meta = fs::metadata(override_dir).map_err(|source| TexturePackError::Io {
                path: override_dir.to_path_buf(),
                source,
            })?;
            if !meta.is_dir() {
                if let Some(extension) = unsupported_archive_extension(override_dir) {
                    return Err(TexturePackError::UnsupportedArchive {
                        path: override_dir.to_path_buf(),
                        extension,
                    });
                }
                return Err(TexturePackError::InvalidPackDirectory {
                    path: override_dir.to_path_buf(),
                    reason: "path is not a directory".into(),
                });
            }
        }
    }

    let canonical_root = fs::canonicalize(override_dir).map_err(|source| TexturePackError::Io {
        path: override_dir.to_path_buf(),
        source,
    })?;
    let canonical_dump_dir = dump_dir.and_then(|d| fs::canonicalize(d).ok());

    let read_dir = fs::read_dir(override_dir).map_err(|source| TexturePackError::Io {
        path: override_dir.to_path_buf(),
        source,
    })?;
    let mut raw_entries = Vec::new();
    for entry in read_dir {
        if is_canceled(cancel) {
            return Err(TexturePackError::StagingCanceled);
        }
        let entry = entry.map_err(|source| TexturePackError::Io {
            path: override_dir.to_path_buf(),
            source,
        })?;
        raw_entries.push((entry.file_name(), entry.path()));
    }
    raw_entries.sort_by(|(a, _), (b, _)| a.cmp(b));

    let mut winners: HashMap<TextureHash, (u8, TextureOverrideEntry, MatchedTextureEntry)> =
        HashMap::new();
    let mut invalid = Vec::new();
    let mut conflicts: Vec<TextureFormatConflict> = Vec::new();

    for (file_name_os, path) in raw_entries {
        if is_canceled(cancel) {
            return Err(TexturePackError::StagingCanceled);
        }
        let file_name = file_name_os.to_string_lossy().into_owned();
        if let Some(hook) = on_entry.as_deref_mut() {
            hook(&file_name);
            if is_canceled(cancel) {
                return Err(TexturePackError::StagingCanceled);
            }
        }

        if !has_single_normal_component(&file_name_os) {
            invalid.push(InvalidTextureFile {
                file_name,
                reason: InvalidTextureFileReason::UnsafePath {
                    detail: "unsafe filename path component".into(),
                },
            });
            continue;
        }

        let sym_meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) => {
                invalid.push(InvalidTextureFile {
                    file_name,
                    reason: InvalidTextureFileReason::Unreadable {
                        detail: err.to_string(),
                    },
                });
                continue;
            }
        };

        if sym_meta.file_type().is_symlink() {
            let target = match fs::canonicalize(&path) {
                Ok(target) => target,
                Err(err) => {
                    invalid.push(InvalidTextureFile {
                        file_name,
                        reason: InvalidTextureFileReason::UnsafePath {
                            detail: format!("broken or unreadable symlink ({err})"),
                        },
                    });
                    continue;
                }
            };
            if !target.starts_with(&canonical_root) {
                invalid.push(InvalidTextureFile {
                    file_name,
                    reason: InvalidTextureFileReason::UnsafePath {
                        detail: "symlink escapes texture pack directory".into(),
                    },
                });
                continue;
            }
            if target.is_dir() {
                invalid.push(InvalidTextureFile {
                    file_name,
                    reason: InvalidTextureFileReason::UnsafePath {
                        detail: "symlink to directory is not allowed in texture pack".into(),
                    },
                });
                continue;
            }
        } else if sym_meta.is_dir() {
            // Skip own dump folder and any nested non-symlink directories.
            if file_name == "dumps"
                || canonical_dump_dir
                    .as_ref()
                    .is_some_and(|dump| fs::canonicalize(&path).ok().as_ref() == Some(dump))
            {
                continue;
            }
            continue;
        } else if !sym_meta.is_file() {
            invalid.push(InvalidTextureFile {
                file_name,
                reason: InvalidTextureFileReason::UnsafePath {
                    detail: "special filesystem entry is not a regular file".into(),
                },
            });
            continue;
        }

        // Ignore dotfiles (e.g., .DS_Store, atomic temp files) after verifying
        // they are not escaping symlinks.
        if file_name.starts_with('.') {
            continue;
        }

        if let Some(extension) = is_nested_archive_extension(&path) {
            invalid.push(InvalidTextureFile {
                file_name,
                reason: InvalidTextureFileReason::UnsupportedArchive { extension },
            });
            continue;
        }

        let Some(ext_raw) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let format = match ext_raw.to_ascii_lowercase().as_str() {
            "png" => TextureOverrideFormat::Png,
            "ktx2" => TextureOverrideFormat::Ktx2,
            _ => continue,
        };

        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let hash = match TextureHash::from_str(stem) {
            Ok(hash) => hash,
            Err(_) => {
                invalid.push(InvalidTextureFile {
                    file_name,
                    reason: InvalidTextureFileReason::InvalidKey {
                        stem: stem.to_owned(),
                    },
                });
                continue;
            }
        };

        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(err) => {
                invalid.push(InvalidTextureFile {
                    file_name,
                    reason: InvalidTextureFileReason::Unreadable {
                        detail: err.to_string(),
                    },
                });
                continue;
            }
        };
        if meta.len() > MAX_OVERRIDE_FILE_BYTES {
            invalid.push(InvalidTextureFile {
                file_name,
                reason: InvalidTextureFileReason::FileTooLarge {
                    bytes: meta.len(),
                    limit: MAX_OVERRIDE_FILE_BYTES,
                },
            });
            continue;
        }
        if meta.len() == 0 {
            invalid.push(InvalidTextureFile {
                file_name,
                reason: InvalidTextureFileReason::MalformedImage {
                    detail: "empty file".into(),
                },
            });
            continue;
        }

        let (width, height, mip_levels, file_len, file_sha256) = if decode_contents {
            let bytes = match read_file_bounded_override(&path, MAX_OVERRIDE_FILE_BYTES) {
                Ok(bytes) => bytes,
                Err(TexturePackError::OverrideFileTooLarge { bytes, limit, .. }) => {
                    invalid.push(InvalidTextureFile {
                        file_name,
                        reason: InvalidTextureFileReason::FileTooLarge { bytes, limit },
                    });
                    continue;
                }
                Err(err) => {
                    invalid.push(InvalidTextureFile {
                        file_name,
                        reason: InvalidTextureFileReason::Unreadable {
                            detail: err.to_string(),
                        },
                    });
                    continue;
                }
            };
            if bytes.is_empty() {
                invalid.push(InvalidTextureFile {
                    file_name,
                    reason: InvalidTextureFileReason::MalformedImage {
                        detail: "empty file".into(),
                    },
                });
                continue;
            }
            let sha = sha256_bytes(&bytes);
            let len = bytes.len() as u64;

            let validated = match format {
                TextureOverrideFormat::Png => decode_png(&bytes).map(|img| {
                    let mips = 32 - img.width().max(img.height()).leading_zeros();
                    (img.width(), img.height(), mips)
                }),
                TextureOverrideFormat::Ktx2 => {
                    decode_ktx2(&bytes).map(|img| (img.width(), img.height(), img.mip_level_count()))
                }
                TextureOverrideFormat::Dds => super::dds_codec::decode_dds(&bytes)
                    .map(|img| (img.width(), img.height(), img.mip_level_count())),
            };
            match validated {
                Ok((w, h, mips)) => (w, h, mips, len, Some(sha)),
                Err(err) => {
                    let reason = match err {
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
                        TexturePackError::PngCodec(detail) | TexturePackError::Ktx2Codec(detail) => {
                            InvalidTextureFileReason::MalformedImage { detail }
                        }
                        other => InvalidTextureFileReason::MalformedImage {
                            detail: other.to_string(),
                        },
                    };
                    invalid.push(InvalidTextureFile { file_name, reason });
                    continue;
                }
            }
        } else {
            (0, 0, 0, meta.len(), None)
        };

        let priority = format_priority(format, ext_raw);
        let mut entry = TextureOverrideEntry::from_path(path, format);
        entry.expected_sha256 = file_sha256;
        let matched_entry = MatchedTextureEntry {
            hash,
            key_label: None,
            file_name: file_name.clone(),
            format,
            width,
            height,
            mip_levels,
            file_len,
            file_sha256,
        };

        match winners.get_mut(&hash) {
            None => {
                winners.insert(hash, (priority, entry, matched_entry));
            }
            Some(existing) => {
                if priority > existing.0 {
                    let old_file = existing.2.file_name.clone();
                    let old_format = existing.2.format;
                    for conflict in conflicts.iter_mut().filter(|c| c.hash == hash) {
                        conflict.winner_file = file_name.clone();
                        conflict.winner_format = format;
                    }
                    conflicts.push(TextureFormatConflict {
                        hash,
                        winner_file: file_name,
                        winner_format: format,
                        shadowed_file: old_file,
                        shadowed_format: old_format,
                    });
                    *existing = (priority, entry, matched_entry);
                } else {
                    conflicts.push(TextureFormatConflict {
                        hash,
                        winner_file: existing.2.file_name.clone(),
                        winner_format: existing.2.format,
                        shadowed_file: file_name,
                        shadowed_format: format,
                    });
                }
            }
        }
    }

    if is_canceled(cancel) {
        return Err(TexturePackError::StagingCanceled);
    }

    let mut entries = HashMap::with_capacity(winners.len());
    let mut matched = Vec::with_capacity(winners.len());
    for (hash, (_, entry, matched_entry)) in winners {
        entries.insert(hash, entry);
        matched.push(matched_entry);
    }
    matched.sort_by(|a, b| a.hash.cmp(&b.hash));
    invalid.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    conflicts.sort_by(|a, b| {
        a.hash
            .cmp(&b.hash)
            .then_with(|| a.shadowed_file.cmp(&b.shadowed_file))
    });

    Ok(StagedTexturePack {
        index: TexturePackIndex {
            entries,
            ..Default::default()
        },
        report: TexturePackScanReport {
            pack_dir: override_dir.to_path_buf(),
            pack_name: pack_display_name(override_dir),
            pack_format: TexturePackFormat::Fn64Native,
            matched,
            invalid,
            conflicts,
        },
    })
}
