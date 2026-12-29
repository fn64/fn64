//! Bounded, zero-extraction single-disk ZIP member inspector for M3 `.nrm`
//! inspection and verified asset reads.
//!
//! Separate from the single-ROM extractor in `crate::archive` so single-ROM
//! skip rules (`__MACOSX/`, `._*`, `.DS_Store`, data descriptors) stay isolated
//! and untouched.
//!
//! ## Clean-room provenance
//! - ZIP framing: PKWARE APPNOTE §§4.3–4.5 (ordinary single-disk subset only:
//!   Stored=0 and raw Deflate=8 via MIT/Apache `flate2` + `crc32fast`).
//!
//! ## Security & structural invariants
//! - Non-blocking regular-file open (`O_NONBLOCK | O_NOCTTY`, `is_file()`) with
//!   hard container cap (`128 MiB`).
//! - Exact EOCD ending, single disk, no ZIP64, encryption or data descriptors.
//!   Only text comments and validated timestamp and owner metadata are ignored.
//! - Exact central-directory bounds (`<= 2 MiB`, `<= 2,048` records) contiguous
//!   with EOCD; every local header must match its central directory entry
//!   (name, flags, method, sizes, CRC-32) and all `[local_header, data_end)`
//!   extents must partition `[0, cd_offset)` with zero overlap and zero hidden
//!   or unindexed gaps.
//! - Strict M3 relative-path confinement (`1..=240` ASCII bytes, `<= 8`
//!   components, `[A-Za-z0-9 ._#-]` only, no traversal, no trailing space/dot,
//!   no Windows device names, no duplicates or case-fold collisions, trailing
//!   `/` permitted only on empty directory entries).
//! - Rejects symlinks, non-regular objects, nested archives (by extension and
//!   decompressed magic), zip bombs (`<= 64 MiB` per member, `<= 256 MiB` total
//!   expanded, expansion ratio `<= 100:1`, streamed `cap + 1` sentinels, exact
//!   deflate input consumption, and full CRC-32 verification before exposing
//!   member bytes).

use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::path::Path;

use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use sha2::{Digest, Sha256};

use super::{open_regular_file_nonblocking, read_file_bounded};

#[cfg(test)]
mod tests;

const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_DIR_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;

const MAGIC_ZIP_LFH: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];
const MAGIC_ZIP_EMPTY: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
const MAGIC_GZIP: [u8; 2] = [0x1F, 0x8B];
const MAGIC_7Z: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

/// Maximum outer ZIP/NRM container bytes (128 MiB).
pub const MAX_ZIP_CONTAINER_BYTES: usize = 128 * 1024 * 1024;
/// Maximum central directory bytes (2 MiB).
pub const MAX_ZIP_CENTRAL_DIR_BYTES: usize = 2 * 1024 * 1024;
/// Maximum number of central directory records.
pub const MAX_ZIP_RECORDS: usize = 2_048;
/// Maximum decompressed bytes per member (64 MiB).
pub const MAX_ZIP_MEMBER_BYTES: usize = 64 * 1024 * 1024;
/// Maximum summed decompressed bytes across all members (256 MiB).
pub const MAX_ZIP_TOTAL_EXPANDED_BYTES: usize = 256 * 1024 * 1024;
/// Maximum allowed expansion ratio (uncompressed / compressed).
pub const MAX_ZIP_EXPANSION_RATIO: u64 = 100;

/// Maximum ASCII byte length of a relative path in the M3 `Rel` grammar.
pub const MAX_REL_PATH_BYTES: usize = 240;
/// Maximum slash-separated path components in the M3 `Rel` grammar.
pub const MAX_REL_PATH_COMPONENTS: usize = 8;

const NESTED_ARCHIVE_EXTENSIONS: &[&str] = &[
    "zip", "nrm", "7z", "rar", "tar", "gz", "bz2", "xz",
];

const WINDOWS_RESERVED_DEVICES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Configurable bounds for [`BoundedZipArchive`] (defaults match M3.2 caps).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZipInspectionLimits {
    pub max_container_bytes: usize,
    pub max_central_dir_bytes: usize,
    pub max_records: usize,
    pub max_member_bytes: usize,
    pub max_total_expanded_bytes: usize,
    pub max_expansion_ratio: u64,
}

impl Default for ZipInspectionLimits {
    fn default() -> Self {
        Self {
            max_container_bytes: MAX_ZIP_CONTAINER_BYTES,
            max_central_dir_bytes: MAX_ZIP_CENTRAL_DIR_BYTES,
            max_records: MAX_ZIP_RECORDS,
            max_member_bytes: MAX_ZIP_MEMBER_BYTES,
            max_total_expanded_bytes: MAX_ZIP_TOTAL_EXPANDED_BYTES,
            max_expansion_ratio: MAX_ZIP_EXPANSION_RATIO,
        }
    }
}

/// Typed validation error for the M3 relative-path confinement grammar.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RelativePathError {
    #[error("path is empty")]
    Empty,
    #[error("path exceeds {MAX_REL_PATH_BYTES} ASCII bytes ({len})")]
    TooLong { len: usize },
    #[error("path contains disallowed backslash")]
    Backslash,
    #[error("path must be relative (leading slash is forbidden)")]
    Absolute,
    #[error("path contains trailing slash where a regular file is required")]
    TrailingSlashDisallowed,
    #[error("path contains empty component")]
    EmptyComponent,
    #[error("path exceeds {MAX_REL_PATH_COMPONENTS} components ({count})")]
    TooManyComponents { count: usize },
    #[error("path contains traversal component {component:?}")]
    DotComponent { component: String },
    #[error("path component {component:?} ends with a space or dot")]
    TrailingSpaceOrDot { component: String },
    #[error("path component {component:?} uses reserved Windows device name")]
    WindowsDeviceName { component: String },
    #[error("path contains disallowed character {byte:#04x}")]
    DisallowedCharacter { byte: u8 },
}

/// Validate a path against the M3 extension of the `Rel` confinement grammar:
/// - `1..=240` ASCII bytes
/// - `1..=8` `/`-separated components (no backslashes, no leading `/`, no `//`)
/// - Each component uses only ASCII letters, digits, space, `.`, `_`, `-`, `#`
/// - Rejects `.` and `..`, trailing space or `.`, and Windows reserved device
///   names
/// - Permits a single trailing `/` ONLY when `allow_trailing_slash` is `true`,
///   returning `Ok(true)` if present and `Ok(false)` otherwise.
pub fn validate_m3_relative_path(
    path: &str,
    allow_trailing_slash: bool,
) -> Result<bool, RelativePathError> {
    if path.is_empty() {
        return Err(RelativePathError::Empty);
    }
    if path.len() > MAX_REL_PATH_BYTES {
        return Err(RelativePathError::TooLong { len: path.len() });
    }
    if path.as_bytes().contains(&b'\\') {
        return Err(RelativePathError::Backslash);
    }
    if path.starts_with('/') {
        return Err(RelativePathError::Absolute);
    }
    let (trimmed, has_trailing_slash) = if let Some(stripped) = path.strip_suffix('/') {
        if !allow_trailing_slash {
            return Err(RelativePathError::TrailingSlashDisallowed);
        }
        (stripped, true)
    } else {
        (path, false)
    };
    if trimmed.is_empty() {
        return Err(RelativePathError::Empty);
    }

    let mut count = 0usize;
    for component in trimmed.split('/') {
        if component.is_empty() {
            return Err(RelativePathError::EmptyComponent);
        }
        count += 1;
        if count > MAX_REL_PATH_COMPONENTS {
            return Err(RelativePathError::TooManyComponents { count });
        }
        if component == "." || component == ".." {
            return Err(RelativePathError::DotComponent {
                component: component.to_owned(),
            });
        }
        if component.ends_with(' ') || component.ends_with('.') {
            return Err(RelativePathError::TrailingSpaceOrDot {
                component: component.to_owned(),
            });
        }
        for &b in component.as_bytes() {
            let allowed = b.is_ascii_alphanumeric()
                || matches!(b, b' ' | b'.' | b'_' | b'-' | b'#');
            if !allowed {
                return Err(RelativePathError::DisallowedCharacter { byte: b });
            }
        }
        let stem = component.split('.').next().unwrap_or(component);
        if WINDOWS_RESERVED_DEVICES
            .iter()
            .any(|dev| stem.eq_ignore_ascii_case(dev))
        {
            return Err(RelativePathError::WindowsDeviceName {
                component: component.to_owned(),
            });
        }
    }

    Ok(has_trailing_slash)
}

/// Loud typed structural/safety error for bounded ZIP inspection.
#[derive(Debug, thiserror::Error)]
pub enum ZipInspectionError {
    #[error("failed to read archive: {0}")]
    Intake(#[from] crate::RomIntakeError),
    #[error("archive exceeds {limit}-byte container limit ({actual} bytes)")]
    ContainerTooLarge { actual: usize, limit: usize },
    #[error("archive too small ({len} bytes) or missing exact end-of-central-directory record")]
    MissingExactEocd { len: usize },
    #[error("ZIP64 archives are not supported")]
    Zip64Unsupported,
    #[error("multi-disk ZIP archives are not supported")]
    MultiDiskUnsupported,
    #[error("central directory exceeds {limit}-byte limit ({actual} bytes)")]
    CentralDirectoryTooLarge { actual: usize, limit: usize },
    #[error("archive record count {actual} exceeds {limit}-record limit")]
    TooManyRecords { actual: usize, limit: usize },
    #[error("malformed ZIP structure: {0}")]
    MalformedStructure(String),
    #[error("hidden or unindexed payload detected: {0}")]
    HiddenPayload(String),
    #[error("overlapping ZIP member extents detected between {first:?} and {second:?}")]
    OverlappingExtents { first: String, second: String },
    #[error("encrypted ZIP entry {name:?} is not supported")]
    EncryptedEntry { name: String },
    #[error("ZIP data descriptor on entry {name:?} is not supported")]
    DataDescriptorUnsupported { name: String },
    #[error("ZIP extra field or comment on entry {name:?} is not supported")]
    ExtraFieldOrCommentUnsupported { name: String },
    #[error("unsupported ZIP flags {flags:#06x} on entry {name:?}")]
    UnsupportedFlags { name: String, flags: u16 },
    #[error("unsupported ZIP compression method {method} on entry {name:?} (only Stored=0 and Deflate=8 allowed)")]
    UnsupportedMethod { name: String, method: u16 },
    #[error("ZIP symlink entry {name:?} is forbidden")]
    SymlinkEntry { name: String },
    #[error("non-regular ZIP entry {name:?} (mode {mode:#06o}) is forbidden")]
    NonRegularEntry { name: String, mode: u16 },
    #[error("invalid UTF-8 filename in ZIP entry #{index}")]
    NonUtf8Filename { index: usize },
    #[error("unsafe path {name:?}: {source}")]
    UnsafePath {
        name: String,
        #[source]
        source: RelativePathError,
    },
    #[error("duplicate or case-colliding ZIP entry {name:?}")]
    DuplicateOrCaseCollision { name: String },
    #[error("nested archive entry {name:?} is forbidden")]
    NestedArchive { name: String },
    #[error("local/central header mismatch for {name:?}: {detail}")]
    HeaderMismatch { name: String, detail: String },
    #[error("ZIP member {name:?} exceeds {limit}-byte limit")]
    MemberTooLarge { name: String, limit: usize },
    #[error("total expanded ZIP bytes ({actual}) exceed {limit}-byte limit")]
    TotalExpandedTooLarge { actual: u64, limit: usize },
    #[error("expansion ratio exceeded on {context} (compressed {compressed}, expanded {expanded}, max {max_ratio}:1)")]
    ExpansionRatioExceeded {
        context: String,
        compressed: u64,
        expanded: u64,
        max_ratio: u64,
    },
    #[error("deflate stream error on {name:?}: {detail}")]
    DeflateError { name: String, detail: String },
    #[error("CRC-32 mismatch on {name:?} (expected {expected:#010x}, got {actual:#010x})")]
    CrcMismatch {
        name: String,
        expected: u32,
        actual: u32,
    },
    #[error("invalid member index {index}")]
    InvalidMemberIndex { index: usize },
}

/// Validated metadata for one member in a [`BoundedZipArchive`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipMemberRecord {
    pub name: String,
    pub is_dir: bool,
    pub method: u16,
    pub flags: u16,
    pub crc32: u32,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub local_header_offset: u32,
    pub(crate) data_offset: usize,
    pub(crate) data_len: usize,
}

/// Read-only, structurally verified single-disk ZIP archive kept in memory
/// with zero filesystem extraction.
#[derive(Clone, Debug)]
pub struct BoundedZipArchive {
    raw: Vec<u8>,
    archive_sha256: [u8; 32],
    limits: ZipInspectionLimits,
    members: Vec<ZipMemberRecord>,
    total_compressed_bytes: u64,
    total_expanded_bytes: u64,
}

impl BoundedZipArchive {
    /// Open `path` non-blockingly as a regular file, read at most
    /// `limits.max_container_bytes`, and perform complete structural and
    /// safety verification.
    pub fn open_file(path: &Path, limits: ZipInspectionLimits) -> Result<Self, ZipInspectionError> {
        let file = open_regular_file_nonblocking(path)?;
        let raw = read_file_bounded(file, path, limits.max_container_bytes)?;
        Self::from_bytes(raw, limits)
    }

    /// Inspect an in-memory ZIP byte buffer under `limits`.
    pub fn from_bytes(
        raw: Vec<u8>,
        limits: ZipInspectionLimits,
    ) -> Result<Self, ZipInspectionError> {
        if raw.len() > limits.max_container_bytes {
            return Err(ZipInspectionError::ContainerTooLarge {
                actual: raw.len(),
                limit: limits.max_container_bytes,
            });
        }
        if raw.len() < 22 {
            return Err(ZipInspectionError::MissingExactEocd { len: raw.len() });
        }

        let eocd_off = exact_eocd(&raw)?;

        // Detect ZIP64 EOCD locator immediately preceding EOCD.
        if eocd_off >= 20 && read_u32_le(&raw, eocd_off - 20) == Some(ZIP64_EOCD_LOCATOR_SIG) {
            return Err(ZipInspectionError::Zip64Unsupported);
        }

        let disk_num = read_u16_le(&raw, eocd_off + 4).unwrap();
        let cd_disk = read_u16_le(&raw, eocd_off + 6).unwrap();
        let entries_on_disk = read_u16_le(&raw, eocd_off + 8).unwrap();
        let total_entries = read_u16_le(&raw, eocd_off + 10).unwrap();
        let cd_size = read_u32_le(&raw, eocd_off + 12).unwrap();
        let cd_offset = read_u32_le(&raw, eocd_off + 16).unwrap();

        if disk_num == u16::MAX
            || cd_disk == u16::MAX
            || entries_on_disk == u16::MAX
            || total_entries == u16::MAX
            || cd_size == u32::MAX
            || cd_offset == u32::MAX
        {
            return Err(ZipInspectionError::Zip64Unsupported);
        }
        if disk_num != 0 || cd_disk != 0 || entries_on_disk != total_entries {
            return Err(ZipInspectionError::MultiDiskUnsupported);
        }
        let record_count = usize::from(total_entries);
        if record_count > limits.max_records {
            return Err(ZipInspectionError::TooManyRecords {
                actual: record_count,
                limit: limits.max_records,
            });
        }
        let cd_size_usize = cd_size as usize;
        if cd_size_usize > limits.max_central_dir_bytes {
            return Err(ZipInspectionError::CentralDirectoryTooLarge {
                actual: cd_size_usize,
                limit: limits.max_central_dir_bytes,
            });
        }
        let cd_start = cd_offset as usize;
        let cd_end = cd_start.checked_add(cd_size_usize).ok_or_else(|| {
            ZipInspectionError::MalformedStructure("central directory offset overflow".into())
        })?;
        if cd_end > eocd_off {
            return Err(ZipInspectionError::MalformedStructure(
                "central directory extends past EOCD".into(),
            ));
        }
        if cd_end != eocd_off {
            return Err(ZipInspectionError::HiddenPayload(format!(
                "{} unindexed byte(s) between central directory end ({cd_end}) and EOCD ({eocd_off})",
                eocd_off - cd_end
            )));
        }

        let mut members = Vec::with_capacity(record_count);
        let mut seen_lower = HashSet::with_capacity(record_count);
        let mut extents: Vec<(usize, usize, String)> = Vec::with_capacity(record_count);
        let mut total_compressed_bytes = 0u64;
        let mut total_expanded_bytes = 0u64;

        let mut cursor = cd_start;
        for index in 0..record_count {
            if cursor.checked_add(46).is_none_or(|end| end > cd_end)
                || read_u32_le(&raw, cursor) != Some(ZIP_CENTRAL_DIR_SIG)
            {
                return Err(ZipInspectionError::MalformedStructure(format!(
                    "malformed central directory header at record {index}"
                )));
            }
            let version_made_by = read_u16_le(&raw, cursor + 4).unwrap();
            let flags = read_u16_le(&raw, cursor + 8).unwrap();
            let method = read_u16_le(&raw, cursor + 10).unwrap();
            let crc32 = read_u32_le(&raw, cursor + 16).unwrap();
            let compressed_size = read_u32_le(&raw, cursor + 20).unwrap();
            let uncompressed_size = read_u32_le(&raw, cursor + 24).unwrap();
            let name_len = usize::from(read_u16_le(&raw, cursor + 28).unwrap());
            let extra_len = usize::from(read_u16_le(&raw, cursor + 30).unwrap());
            let comment_len = usize::from(read_u16_le(&raw, cursor + 32).unwrap());
            let disk_start = read_u16_le(&raw, cursor + 34).unwrap();
            let external_attrs = read_u32_le(&raw, cursor + 38).unwrap();
            let local_header_offset = read_u32_le(&raw, cursor + 42).unwrap();

            let name_start = cursor + 46;
            let name_end = name_start.checked_add(name_len).ok_or_else(|| {
                ZipInspectionError::MalformedStructure("central directory name overflow".into())
            })?;
            let next = name_end
                .checked_add(extra_len)
                .and_then(|v| v.checked_add(comment_len))
                .ok_or_else(|| {
                    ZipInspectionError::MalformedStructure(
                        "central directory record length overflow".into(),
                    )
                })?;
            if next > cd_end {
                return Err(ZipInspectionError::MalformedStructure(format!(
                    "central directory record {index} truncated"
                )));
            }
            let name_str = std::str::from_utf8(&raw[name_start..name_end])
                .map_err(|_| ZipInspectionError::NonUtf8Filename { index })?;
            let name = name_str.to_owned();
            cursor = next;

            if disk_start != 0 {
                return Err(ZipInspectionError::MultiDiskUnsupported);
            }
            if compressed_size == u32::MAX
                || uncompressed_size == u32::MAX
                || local_header_offset == u32::MAX
            {
                return Err(ZipInspectionError::Zip64Unsupported);
            }
            if !valid_extra_fields(&raw[name_end..name_end + extra_len], Header::Central)
                || !text_comment(&raw[name_end + extra_len..next])
            {
                return Err(ZipInspectionError::ExtraFieldOrCommentUnsupported { name });
            }
            if flags & 0x2041 != 0 {
                return Err(ZipInspectionError::EncryptedEntry { name });
            }
            if flags & 0x0008 != 0 {
                return Err(ZipInspectionError::DataDescriptorUnsupported { name });
            }
            if method != ZIP_METHOD_STORED && method != ZIP_METHOD_DEFLATE {
                return Err(ZipInspectionError::UnsupportedMethod { name, method });
            }
            let allowed_flags = if method == ZIP_METHOD_DEFLATE {
                0x0800 | 0x0006
            } else {
                0x0800
            };
            if flags & !allowed_flags != 0 {
                return Err(ZipInspectionError::UnsupportedFlags { name, flags });
            }

            let is_dir = validate_m3_relative_path(&name, true).map_err(|source| {
                ZipInspectionError::UnsafePath {
                    name: name.clone(),
                    source,
                }
            })?;

            validate_external_attrs(&name, version_made_by, external_attrs, is_dir)?;

            if is_dir
                && (compressed_size != 0
                    || uncompressed_size != 0
                    || method != ZIP_METHOD_STORED
                    || crc32 != 0)
            {
                return Err(ZipInspectionError::MalformedStructure(format!(
                    "directory entry {name:?} must be empty and stored"
                )));
            }

            let canonical_lower = name.trim_end_matches('/').to_ascii_lowercase();
            if !seen_lower.insert(canonical_lower) {
                return Err(ZipInspectionError::DuplicateOrCaseCollision { name });
            }

            if !is_dir && has_nested_archive_extension(&name) {
                return Err(ZipInspectionError::NestedArchive { name });
            }

            if uncompressed_size as usize > limits.max_member_bytes {
                return Err(ZipInspectionError::MemberTooLarge {
                    name,
                    limit: limits.max_member_bytes,
                });
            }
            if method == ZIP_METHOD_STORED && compressed_size != uncompressed_size {
                return Err(ZipInspectionError::MalformedStructure(format!(
                    "stored entry {name:?} compressed_size ({compressed_size}) != uncompressed_size ({uncompressed_size})"
                )));
            }
            check_ratio(
                &name,
                u64::from(compressed_size),
                u64::from(uncompressed_size),
                limits.max_expansion_ratio,
            )?;

            total_compressed_bytes = total_compressed_bytes
                .checked_add(u64::from(compressed_size))
                .ok_or_else(|| {
                    ZipInspectionError::MalformedStructure("total compressed size overflow".into())
                })?;
            total_expanded_bytes = total_expanded_bytes
                .checked_add(u64::from(uncompressed_size))
                .ok_or_else(|| ZipInspectionError::TotalExpandedTooLarge {
                    actual: u64::MAX,
                    limit: limits.max_total_expanded_bytes,
                })?;
            if total_expanded_bytes > limits.max_total_expanded_bytes as u64 {
                return Err(ZipInspectionError::TotalExpandedTooLarge {
                    actual: total_expanded_bytes,
                    limit: limits.max_total_expanded_bytes,
                });
            }

            // Verify matching local file header.
            let lfh = local_header_offset as usize;
            if lfh.checked_add(30).is_none_or(|end| end > cd_start)
                || read_u32_le(&raw, lfh) != Some(ZIP_LOCAL_HEADER_SIG)
            {
                return Err(ZipInspectionError::HeaderMismatch {
                    name,
                    detail: "missing or out-of-bounds local file header".into(),
                });
            }
            let lfh_flags = read_u16_le(&raw, lfh + 6).unwrap();
            let lfh_method = read_u16_le(&raw, lfh + 8).unwrap();
            let lfh_crc32 = read_u32_le(&raw, lfh + 14).unwrap();
            let lfh_comp = read_u32_le(&raw, lfh + 18).unwrap();
            let lfh_uncomp = read_u32_le(&raw, lfh + 22).unwrap();
            let lfh_name_len = usize::from(read_u16_le(&raw, lfh + 26).unwrap());
            let lfh_extra_len = usize::from(read_u16_le(&raw, lfh + 28).unwrap());
            if lfh_flags != flags
                || lfh_method != method
                || lfh_crc32 != crc32
                || lfh_comp != compressed_size
                || lfh_uncomp != uncompressed_size
            {
                return Err(ZipInspectionError::HeaderMismatch {
                    name,
                    detail: "local header flags, method, sizes, or CRC differ from central directory"
                        .into(),
                });
            }
            let lfh_name_start = lfh + 30;
            let lfh_name_end = lfh_name_start.checked_add(lfh_name_len).ok_or_else(|| {
                ZipInspectionError::HeaderMismatch {
                    name: name.clone(),
                    detail: "local header name overflow".into(),
                }
            })?;
            if lfh_name_end > cd_start || &raw[lfh_name_start..lfh_name_end] != name.as_bytes() {
                return Err(ZipInspectionError::HeaderMismatch {
                    name,
                    detail: "local header filename differs from central directory".into(),
                });
            }
            let data_offset = lfh_name_end
                .checked_add(lfh_extra_len)
                .filter(|&end| end <= cd_start)
                .ok_or_else(|| {
                    ZipInspectionError::MalformedStructure("truncated local extra fields".into())
                })?;
            if !valid_extra_fields(&raw[lfh_name_end..data_offset], Header::Local) {
                return Err(ZipInspectionError::ExtraFieldOrCommentUnsupported { name });
            }
            let data_len = compressed_size as usize;
            let data_end = data_offset.checked_add(data_len).ok_or_else(|| {
                ZipInspectionError::MalformedStructure("local member extent overflow".into())
            })?;
            if data_end > cd_start {
                return Err(ZipInspectionError::MalformedStructure(format!(
                    "member {name:?} payload extends past central directory"
                )));
            }

            extents.push((lfh, data_end, name.clone()));
            members.push(ZipMemberRecord {
                name,
                is_dir,
                method,
                flags,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
                data_offset,
                data_len,
            });
        }

        if cursor != cd_end {
            return Err(ZipInspectionError::HiddenPayload(format!(
                "{} unindexed trailing byte(s) inside central directory",
                cd_end - cursor
            )));
        }

        // Verify all member extents are strictly disjoint AND partition [0, cd_start)
        // with zero hidden or unindexed gaps.
        extents.sort_by_key(|(start, end, _)| (*start, *end));
        if extents.is_empty() {
            if cd_start != 0 {
                return Err(ZipInspectionError::HiddenPayload(format!(
                    "{cd_start} unindexed byte(s) before central directory in empty archive"
                )));
            }
        } else {
            if extents[0].0 != 0 {
                return Err(ZipInspectionError::HiddenPayload(format!(
                    "{} unindexed leading byte(s) before first member {:?}",
                    extents[0].0, extents[0].2
                )));
            }
            for pair in extents.windows(2) {
                let (_, prev_end, ref prev_name) = pair[0];
                let (next_start, _, ref next_name) = pair[1];
                if next_start < prev_end {
                    return Err(ZipInspectionError::OverlappingExtents {
                        first: prev_name.clone(),
                        second: next_name.clone(),
                    });
                }
                if next_start > prev_end {
                    return Err(ZipInspectionError::HiddenPayload(format!(
                        "{} unindexed gap byte(s) between {:?} and {:?}",
                        next_start - prev_end,
                        prev_name,
                        next_name
                    )));
                }
            }
            let (_, last_end, ref last_name) = extents[extents.len() - 1];
            if last_end != cd_start {
                return Err(ZipInspectionError::HiddenPayload(format!(
                    "{} unindexed byte(s) between last member {:?} and central directory",
                    cd_start - last_end,
                    last_name
                )));
            }
        }

        check_ratio(
            "archive total",
            total_compressed_bytes,
            total_expanded_bytes,
            limits.max_expansion_ratio,
        )?;

        let digest = Sha256::digest(&raw);
        let mut archive_sha256 = [0u8; 32];
        archive_sha256.copy_from_slice(&digest);

        Ok(Self {
            raw,
            archive_sha256,
            limits,
            members,
            total_compressed_bytes,
            total_expanded_bytes,
        })
    }

    pub fn archive_sha256(&self) -> [u8; 32] {
        self.archive_sha256
    }

    pub fn container_len(&self) -> usize {
        self.raw.len()
    }

    pub fn total_compressed_bytes(&self) -> u64 {
        self.total_compressed_bytes
    }

    pub fn total_expanded_bytes(&self) -> u64 {
        self.total_expanded_bytes
    }

    pub fn members(&self) -> &[ZipMemberRecord] {
        &self.members
    }

    /// Stream, bound-check, verify exact deflate consumption, verify CRC-32,
    /// and check for nested-archive magic before returning member bytes.
    pub fn read_member_bytes(
        &self,
        index: usize,
        per_call_max_bytes: usize,
    ) -> Result<Vec<u8>, ZipInspectionError> {
        let member = self
            .members
            .get(index)
            .ok_or(ZipInspectionError::InvalidMemberIndex { index })?;
        if member.is_dir {
            return Ok(Vec::new());
        }
        let hard_cap = per_call_max_bytes.min(self.limits.max_member_bytes);
        if member.uncompressed_size as usize > hard_cap {
            return Err(ZipInspectionError::MemberTooLarge {
                name: member.name.clone(),
                limit: hard_cap,
            });
        }
        // Cap streaming to min(hard_cap, declared_uncompressed) with a +1
        // sentinel so forged small headers cannot cause unbounded expansion.
        let stream_cap = hard_cap.min(member.uncompressed_size as usize);
        let compressed = &self.raw[member.data_offset..member.data_offset + member.data_len];

        let out = match member.method {
            ZIP_METHOD_STORED => {
                if compressed.len() > stream_cap {
                    return Err(ZipInspectionError::MemberTooLarge {
                        name: member.name.clone(),
                        limit: stream_cap,
                    });
                }
                compressed.to_vec()
            }
            ZIP_METHOD_DEFLATE => {
                let mut decoder = DeflateDecoder::new(Cursor::new(compressed));
                let mut out = Vec::new();
                let limit_plus_one = (stream_cap as u64).saturating_add(1);
                let mut limited = (&mut decoder).take(limit_plus_one);
                let mut chunk = [0u8; 32 * 1024];
                loop {
                    let n = limited.read(&mut chunk).map_err(|err| {
                        ZipInspectionError::DeflateError {
                            name: member.name.clone(),
                            detail: err.to_string(),
                        }
                    })?;
                    if n == 0 {
                        break;
                    }
                    if out.len() + n > stream_cap {
                        // Distinguish ratio bomb from member cap.
                        let actual_expanded = (out.len() + n) as u64;
                        check_ratio(
                            &member.name,
                            compressed.len() as u64,
                            actual_expanded,
                            self.limits.max_expansion_ratio,
                        )?;
                        return Err(ZipInspectionError::MemberTooLarge {
                            name: member.name.clone(),
                            limit: stream_cap,
                        });
                    }
                    out.extend_from_slice(&chunk[..n]);
                }
                // Verify exact deflate stream consumption (no unconsumed trailing bytes).
                if decoder.total_in() != compressed.len() as u64 {
                    return Err(ZipInspectionError::DeflateError {
                        name: member.name.clone(),
                        detail: format!(
                            "deflate stream consumed {} of {} compressed bytes",
                            decoder.total_in(),
                            compressed.len()
                        ),
                    });
                }
                out
            }
            other => {
                return Err(ZipInspectionError::UnsupportedMethod {
                    name: member.name.clone(),
                    method: other,
                });
            }
        };

        if out.len() != member.uncompressed_size as usize {
            return Err(ZipInspectionError::DeflateError {
                name: member.name.clone(),
                detail: format!(
                    "expanded length {} does not match header {}",
                    out.len(),
                    member.uncompressed_size
                ),
            });
        }
        check_ratio(
            &member.name,
            compressed.len() as u64,
            out.len() as u64,
            self.limits.max_expansion_ratio,
        )?;

        let mut crc = Crc32Hasher::new();
        crc.update(&out);
        let actual_crc = crc.finalize();
        if actual_crc != member.crc32 {
            return Err(ZipInspectionError::CrcMismatch {
                name: member.name.clone(),
                expected: member.crc32,
                actual: actual_crc,
            });
        }

        if has_nested_archive_magic(&out) {
            return Err(ZipInspectionError::NestedArchive {
                name: member.name.clone(),
            });
        }

        Ok(out)
    }
}

// APPNOTE 4.3.16: only an EOCD whose declared comment ends exactly at EOF
// can delimit the directory. Reject competing interpretations.
fn exact_eocd(raw: &[u8]) -> Result<usize, ZipInspectionError> {
    let last = raw.len() - 22;
    let mut candidates = (last.saturating_sub(u16::MAX as usize)..=last)
        .rev()
        .filter(|&off| {
            read_u32_le(raw, off) == Some(ZIP_EOCD_SIG)
                && read_u16_le(raw, off + 20) == Some((last - off) as u16)
        });
    let offset = candidates
        .next()
        .ok_or(ZipInspectionError::MissingExactEocd { len: raw.len() })?;
    if candidates.next().is_some() || !text_comment(&raw[offset + 22..]) {
        return Err(ZipInspectionError::HiddenPayload(
            "ambiguous EOCD or non-text archive comment".into(),
        ));
    }
    Ok(offset)
}

fn text_comment(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|text| {
        text.chars()
            .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
    })
}

#[derive(Clone, Copy)]
enum Header {
    Local,
    Central,
}

// APPNOTE 4.5 extra records. Only inert time and owner metadata is
// admitted. A second name, link, size or encryption field is never safe.
fn valid_extra_fields(mut bytes: &[u8], header: Header) -> bool {
    let mut seen = 0;
    while !bytes.is_empty() {
        let (Some(tag), Some(len)) = (read_u16_le(bytes, 0), read_u16_le(bytes, 2)) else {
            return false;
        };
        let Some((data, rest)) = bytes[4..].split_at_checked(usize::from(len)) else {
            return false;
        };
        let bit = match tag {
            // Extended timestamp. Only mtime appears in the central record
            // even if the flags also announce local access/creation times.
            0x5455 => {
                let Some((&flags, times)) = data.split_first() else {
                    return false;
                };
                let fields = match header {
                    Header::Central => flags & 1,
                    Header::Local => flags,
                };
                if flags & !7 != 0 || times.len() != 4 * fields.count_ones() as usize {
                    return false;
                }
                1
            }
            // Info-ZIP Unix v1, independently length-prefixed uid and gid.
            0x7875 => {
                let [1, uid_len @ 1..=8, ids @ ..] = data else {
                    return false;
                };
                let Some([gid_len @ 1..=8, gid @ ..]) = ids.get(usize::from(*uid_len)..) else {
                    return false;
                };
                if gid.len() != usize::from(*gid_len) {
                    return false;
                }
                2
            }
            // NTFS reserved word and one tag containing three FILETIMEs.
            0x000a if data.len() == 32 && data.starts_with(&[0, 0, 0, 0, 1, 0, 24, 0]) => 4,
            _ => return false,
        };
        if seen & bit != 0 {
            return false;
        }
        seen |= bit;
        bytes = rest;
    }
    true
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let slice = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes(slice.try_into().ok()?))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let slice = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn check_ratio(
    context: &str,
    compressed: u64,
    expanded: u64,
    max_ratio: u64,
) -> Result<(), ZipInspectionError> {
    if compressed == 0 {
        if expanded != 0 {
            return Err(ZipInspectionError::ExpansionRatioExceeded {
                context: context.to_owned(),
                compressed,
                expanded,
                max_ratio,
            });
        }
        return Ok(());
    }
    let allowed = compressed.saturating_mul(max_ratio);
    if expanded > allowed {
        return Err(ZipInspectionError::ExpansionRatioExceeded {
            context: context.to_owned(),
            compressed,
            expanded,
            max_ratio,
        });
    }
    Ok(())
}

fn validate_external_attrs(
    name: &str,
    version_made_by: u16,
    external_attrs: u32,
    is_dir: bool,
) -> Result<(), ZipInspectionError> {
    let host_os = (version_made_by >> 8) as u8;
    let unix_mode = (external_attrs >> 16) as u16;
    let file_type = unix_mode & 0o170000;
    let dos_attrs = (external_attrs & 0xFF) as u8;

    // Reject MS-DOS volume label bit unconditionally.
    if dos_attrs & 0x08 != 0 {
        return Err(ZipInspectionError::NonRegularEntry {
            name: name.to_owned(),
            mode: unix_mode,
        });
    }
    // Reject MS-DOS directory bit on regular-named entries.
    if !is_dir && (dos_attrs & 0x10 != 0) && file_type == 0 {
        return Err(ZipInspectionError::NonRegularEntry {
            name: name.to_owned(),
            mode: unix_mode,
        });
    }

    // Check POSIX mode bits whenever present (Unix=3, macOS=19, or any nonzero S_IFMT).
    if matches!(host_os, 3 | 19) || file_type != 0 {
        match file_type {
            0o120000 => {
                return Err(ZipInspectionError::SymlinkEntry {
                    name: name.to_owned(),
                });
            }
            0o040000 => {
                if !is_dir {
                    return Err(ZipInspectionError::NonRegularEntry {
                        name: name.to_owned(),
                        mode: unix_mode,
                    });
                }
            }
            0o100000 | 0 => {
                if is_dir && file_type == 0o100000 {
                    return Err(ZipInspectionError::NonRegularEntry {
                        name: name.to_owned(),
                        mode: unix_mode,
                    });
                }
            }
            _ => {
                return Err(ZipInspectionError::NonRegularEntry {
                    name: name.to_owned(),
                    mode: unix_mode,
                });
            }
        }
    }
    Ok(())
}

fn has_nested_archive_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            NESTED_ARCHIVE_EXTENSIONS
                .iter()
                .any(|nested| ext.eq_ignore_ascii_case(nested))
        })
}

fn has_nested_archive_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(&MAGIC_ZIP_LFH)
        || bytes.starts_with(&MAGIC_ZIP_EMPTY)
        || bytes.starts_with(&MAGIC_7Z)
        || bytes.starts_with(&MAGIC_GZIP)
}
