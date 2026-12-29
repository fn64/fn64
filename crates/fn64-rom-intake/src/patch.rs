//! Clean-room, bounded BPS v1 and IPS soft-patching engine for normalized
//! canonical big-endian `.z64` N64 ROM images.
//!
//! Provenance (public binary format specifications):
//! - **BPS v1 (Beat Patching System):** `BPS1` magic, bijective base-128 VLQ
//!   integers (`source_size`, `target_size`, `metadata_size`), 4 action types
//!   (`SourceRead`, `TargetRead`, `SourceCopy`, `TargetCopy`), and little-endian
//!   IEEE 802.3 CRC-32 footer (`source_crc32`, `target_crc32`, `patch_crc32`).
//! - **IPS (International Patching System):** `PATCH` header, 24-bit big-endian
//!   offset + 16-bit big-endian length records, 0-length RLE records (`u16`
//!   count + fill byte), `EOF` sentinel, and optional 3-byte big-endian
//!   truncation suffix.
//!
//! Security & immutability invariants:
//! - Patches always apply in memory against normalized big-endian `.z64` bytes;
//!   the original source ROM file on disk is never modified.
//! - Patch files are opened with `O_NONBLOCK | O_NOCTTY` on Unix and verified
//!   as regular files before bounded reading up to [`MAX_PATCH_BYTES`].
//! - Output size is strictly bounded by `max_output_bytes` ([`MAX_ROM_BYTES`]
//!   for cartridge intake) and the derived ROM is revalidated as canonical
//!   big-endian `.z64` before returning.

pub mod vcdiff;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crc32fast::Hasher as Crc32Hasher;
use fn64_title::sha256_hex;

pub use vcdiff::{apply_vcdiff, VcdiffErrorDetail, VcdiffReason, VcdiffSection};

use crate::{
    archive, ingest_rom_file, normalize_rom_bytes, NormalizedRomImage, RomByteOrder,
    RomIntakeError, MAGIC_Z64, MAX_ROM_BYTES,
};

/// Hard file-read ceiling for soft-patch files (65 MiB: accommodates any
/// full-replacement patch for a 64 MiB N64 cartridge plus framing/metadata).
pub const MAX_PATCH_BYTES: usize = 65 * 1024 * 1024;

const MAGIC_BPS1: &[u8; 4] = b"BPS1";
const MAGIC_IPS: &[u8; 5] = b"PATCH";
const IPS_EOF: &[u8; 3] = b"EOF";
const MAGIC_VCDIFF: &[u8; 4] = &[0xD6, 0xC3, 0xC4, 0x00];
const MAGIC_UPS1: &[u8; 4] = b"UPS1";

/// Supported soft-patch container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PatchFormat {
    /// Beat Patching System v1 (`BPS1`), with source, target, and patch CRC-32.
    Bps,
    /// International Patching System (`PATCH`..`EOF`), with RLE and truncation.
    Ips,
    /// RFC 3284 VCDIFF (`D6 C3 C4 00`), profile-only at the shell boundary.
    Vcdiff,
}

impl PatchFormat {
    /// Whether this format validates the base ROM checksum before launch.
    pub const fn verifies_source_checksum(self) -> bool {
        match self {
            Self::Bps => true,
            Self::Ips | Self::Vcdiff => false,
        }
    }

    /// Lowercase canonical token used in mod-profile manifests and receipts.
    pub const fn token(self) -> &'static str {
        match self {
            Self::Bps => "bps",
            Self::Ips => "ips",
            Self::Vcdiff => "vcdiff",
        }
    }

    /// Parse from a lowercase mod-profile format token (`"bps"`, `"ips"`, `"vcdiff"`).
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "bps" => Some(Self::Bps),
            "ips" => Some(Self::Ips),
            "vcdiff" => Some(Self::Vcdiff),
            _ => None,
        }
    }
}

impl fmt::Display for PatchFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bps => "BPS",
            Self::Ips => "IPS",
            Self::Vcdiff => "VCDIFF",
        })
    }
}

/// Loud, typed soft-patching error distinguishing base ROM mismatches, corrupt
/// patch checksums, malformed streams, size-cap violations, and unsupported
/// formats.
#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    #[error("failed to read patch {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error(
        "refusing non-regular patch file {} (FIFOs, devices, sockets, and directories are not allowed)",
        path.display()
    )]
    NotRegularFile { path: PathBuf },
    #[error("patch file {} exceeds the {limit_bytes}-byte ceiling", path.display())]
    PatchFileTooLarge { limit_bytes: usize, path: PathBuf },
    #[error(transparent)]
    SourceRomIntake(#[from] RomIntakeError),
    #[error("unsupported patch format `{format}` ({hint})")]
    UnsupportedFormat {
        format: &'static str,
        hint: &'static str,
    },
    #[error(
        "corrupt {format} patch checksum (expected CRC-32 {expected:#010x}, got {actual:#010x})"
    )]
    CorruptPatchChecksum {
        format: PatchFormat,
        expected: u32,
        actual: u32,
    },
    #[error(
        "wrong base ROM for BPS patch: expected {expected} source bytes, got {actual} bytes"
    )]
    SourceSizeMismatch { expected: u64, actual: usize },
    #[error(
        "wrong base ROM for BPS patch: expected source CRC-32 {expected:#010x}, got {actual:#010x}"
    )]
    SourceChecksumMismatch { expected: u32, actual: u32 },
    #[error(
        "patched output failed BPS target CRC-32 check (expected {expected:#010x}, got {actual:#010x})"
    )]
    TargetChecksumMismatch { expected: u32, actual: u32 },
    #[error("patched output size ({target_bytes} bytes) exceeds the {limit_bytes}-byte ceiling")]
    OutputExceedsLimit {
        target_bytes: u64,
        limit_bytes: usize,
    },
    #[error("malformed {format} patch: {detail}")]
    MalformedPatch { format: PatchFormat, detail: String },
    #[error("VCDIFF decode failed: {0}")]
    Vcdiff(VcdiffErrorDetail),
    #[error(
        "VCDIFF patches require a pinned mod profile (--mod-profile); \
         legacy single --patch supports BPS and IPS only"
    )]
    VcdiffRequiresProfile,
    #[error("patched ROM failed canonical .z64 validation: {source}")]
    InvalidDerivedRom { source: RomIntakeError },
    #[error(
        "{format} patch produced a derived ROM identical to the unpatched source ({sha256}); \
         refusing launch so unpatched save storage cannot be overwritten"
    )]
    NoOpPatch { format: PatchFormat, sha256: String },
}

/// Immutable provenance receipt recording how a derived ROM image was produced
/// from a normalized base ROM and a soft-patch file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchProvenance {
    /// Original byte order of the user-supplied source ROM before normalization.
    pub source_order: RomByteOrder,
    /// Lowercase 64-hex SHA-256 of the normalized big-endian `.z64` source ROM.
    pub source_sha256: String,
    /// IEEE 802.3 CRC-32 of the normalized big-endian `.z64` source ROM.
    pub source_crc32: u32,
    /// Byte length of the normalized big-endian `.z64` source ROM.
    pub source_len: usize,
    /// Soft-patch format applied (`BPS` or `IPS`).
    pub patch_format: PatchFormat,
    /// Lowercase 64-hex SHA-256 of the raw patch file bytes.
    pub patch_sha256: String,
    /// Byte length of the raw patch file.
    pub patch_len: usize,
    /// Whether the patch format verified the base ROM CRC-32 (true for BPS v1,
    /// false for IPS which carries no checksums).
    pub source_verified_by_patch: bool,
    /// Lowercase 64-hex SHA-256 of the derived canonical big-endian `.z64` ROM.
    pub derived_sha256: String,
    /// IEEE 802.3 CRC-32 of the derived canonical big-endian `.z64` ROM.
    pub derived_crc32: u32,
    /// Byte length of the derived canonical big-endian `.z64` ROM.
    pub derived_len: usize,
}

impl PatchProvenance {
    /// Clear pre-launch identity preview (`source -> derived`) for CLI and UI
    /// launch diagnostics.
    pub fn identity_preview(&self) -> String {
        let verification = if self.source_verified_by_patch {
            "base CRC-32 verified"
        } else {
            match self.patch_format {
                PatchFormat::Ips => "IPS carries no base checksum",
                PatchFormat::Vcdiff => "VCDIFF carries no base checksum",
                PatchFormat::Bps => "base CRC-32 verified",
            }
        };
        format!(
            "soft-patch ({}, {verification}): source {} ({} bytes) -> derived {} ({} bytes) [patch {}]",
            self.patch_format,
            self.source_sha256,
            self.source_len,
            self.derived_sha256,
            self.derived_len,
            self.patch_sha256,
        )
    }

    /// True when the patch changed the normalized ROM identity.
    pub fn is_identity_changed(&self) -> bool {
        self.source_sha256 != self.derived_sha256
    }
}

/// Canonical big-endian `.z64` derived ROM image produced in memory by
/// soft-patching a normalized source ROM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchedRomImage {
    /// Revalidated canonical big-endian `.z64` derived ROM image.
    pub image: NormalizedRomImage,
    /// Source -> patch -> derived provenance receipt.
    pub provenance: PatchProvenance,
}

/// Detect the soft-patch format from its leading magic bytes.
pub fn detect_patch_format(patch: &[u8]) -> Result<PatchFormat, PatchError> {
    if patch.starts_with(MAGIC_BPS1) {
        return Ok(PatchFormat::Bps);
    }
    if patch.starts_with(MAGIC_IPS) {
        return Ok(PatchFormat::Ips);
    }
    if patch.starts_with(MAGIC_VCDIFF) {
        return Ok(PatchFormat::Vcdiff);
    }
    if patch.starts_with(&MAGIC_VCDIFF[..3]) {
        return Err(PatchError::Vcdiff(VcdiffErrorDetail {
            reason: VcdiffReason::UnsupportedVersion,
            window: None,
            section: VcdiffSection::Header,
            offset: 3,
            limit: Some(0),
        }));
    }
    if patch.starts_with(MAGIC_UPS1) {
        return Err(PatchError::UnsupportedFormat {
            format: "UPS",
            hint: "supply a .bps (BPS1), .ips (PATCH), or profile VCDIFF patch",
        });
    }
    Err(PatchError::UnsupportedFormat {
        format: "unknown",
        hint: "expected a BPS (.bps, magic BPS1), IPS (.ips, magic PATCH), or profile VCDIFF patch file",
    })
}

/// Read a patch file from disk using non-blocking regular-file verification and
/// a hard [`MAX_PATCH_BYTES`] ceiling.
pub fn read_patch_file(path: &Path) -> Result<Vec<u8>, PatchError> {
    let file = archive::open_regular_file_nonblocking(path).map_err(|err| match err {
        RomIntakeError::Io { path, source } => PatchError::Io { path, source },
        RomIntakeError::NotRegularFile { path } => PatchError::NotRegularFile { path },
        other => PatchError::SourceRomIntake(other),
    })?;
    archive::read_file_bounded(file, path, MAX_PATCH_BYTES).map_err(|err| match err {
        RomIntakeError::Io { path, source } => PatchError::Io { path, source },
        RomIntakeError::ExceedsSizeLimit { limit_bytes, .. } => PatchError::PatchFileTooLarge {
            limit_bytes,
            path: path.to_path_buf(),
        },
        other => PatchError::SourceRomIntake(other),
    })
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Crc32Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let slice = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn read_bps_vlq(buf: &[u8], pos: &mut usize) -> Result<u64, PatchError> {
    let mut data: u64 = 0;
    let mut shift: u64 = 1;
    loop {
        let byte = *buf.get(*pos).ok_or_else(|| PatchError::MalformedPatch {
            format: PatchFormat::Bps,
            detail: "unexpected end of BPS stream while reading VLQ integer".into(),
        })?;
        *pos += 1;
        let term =
            u64::from(byte & 0x7f)
                .checked_mul(shift)
                .ok_or_else(|| PatchError::MalformedPatch {
                    format: PatchFormat::Bps,
                    detail: "BPS VLQ integer overflow".into(),
                })?;
        data = data
            .checked_add(term)
            .ok_or_else(|| PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                detail: "BPS VLQ integer overflow".into(),
            })?;
        if (byte & 0x80) != 0 {
            return Ok(data);
        }
        shift = shift
            .checked_shl(7)
            .ok_or_else(|| PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                detail: "BPS VLQ shift overflow".into(),
            })?;
        data = data
            .checked_add(shift)
            .ok_or_else(|| PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                detail: "BPS VLQ integer overflow".into(),
            })?;
    }
}

fn decode_bps_signed_delta(raw: u64) -> i128 {
    let magnitude = i128::from(raw >> 1);
    if (raw & 1) != 0 {
        -magnitude
    } else {
        magnitude
    }
}

/// Apply a BPS v1 (`BPS1`) patch to `source`, strictly validating patch CRC-32,
/// source size, source CRC-32, target size cap (`max_output_bytes`), action
/// bounds, and target CRC-32.
pub fn apply_bps(
    source: &[u8],
    patch: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<u8>, PatchError> {
    if !patch.starts_with(MAGIC_BPS1) {
        return Err(detect_patch_format(patch).err().unwrap_or_else(|| {
            PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                detail: "missing BPS1 magic header".into(),
            }
        }));
    }
    // 4-byte magic + 12-byte CRC-32 footer.
    if patch.len() < 16 {
        return Err(PatchError::MalformedPatch {
            format: PatchFormat::Bps,
            detail: format!("BPS patch too short ({} bytes; minimum is 16)", patch.len()),
        });
    }

    let footer_start = patch.len() - 12;
    let expected_source_crc = read_u32_le(patch, footer_start).unwrap();
    let expected_target_crc = read_u32_le(patch, footer_start + 4).unwrap();
    let expected_patch_crc = read_u32_le(patch, footer_start + 8).unwrap();

    // Validate the patch container checksum before trusting any header or action bytes.
    let actual_patch_crc = crc32(&patch[..patch.len() - 4]);
    if actual_patch_crc != expected_patch_crc {
        return Err(PatchError::CorruptPatchChecksum {
            format: PatchFormat::Bps,
            expected: expected_patch_crc,
            actual: actual_patch_crc,
        });
    }

    let body = &patch[..footer_start];
    let mut pos = MAGIC_BPS1.len();

    let source_size = read_bps_vlq(body, &mut pos)?;
    let target_size = read_bps_vlq(body, &mut pos)?;
    let metadata_size = read_bps_vlq(body, &mut pos)?;

    if source_size != source.len() as u64 {
        return Err(PatchError::SourceSizeMismatch {
            expected: source_size,
            actual: source.len(),
        });
    }
    let actual_source_crc = crc32(source);
    if actual_source_crc != expected_source_crc {
        return Err(PatchError::SourceChecksumMismatch {
            expected: expected_source_crc,
            actual: actual_source_crc,
        });
    }
    if target_size > max_output_bytes as u64 {
        return Err(PatchError::OutputExceedsLimit {
            target_bytes: target_size,
            limit_bytes: max_output_bytes,
        });
    }
    let target_len = usize::try_from(target_size).map_err(|_| PatchError::OutputExceedsLimit {
        target_bytes: target_size,
        limit_bytes: max_output_bytes,
    })?;

    let metadata_len =
        usize::try_from(metadata_size).map_err(|_| PatchError::MalformedPatch {
            format: PatchFormat::Bps,
            detail: "BPS metadata_size overflows usize".into(),
        })?;
    pos = pos
        .checked_add(metadata_len)
        .filter(|&end| end <= body.len())
        .ok_or_else(|| PatchError::MalformedPatch {
            format: PatchFormat::Bps,
            detail: "BPS metadata extends past end of patch body".into(),
        })?;

    // Cap initial reservation so a tiny malformed patch declaring a large
    // target_size cannot force an upfront 64 MiB allocation before failing.
    let mut output = Vec::with_capacity(target_len.min(1024 * 1024));
    let mut source_rel: i128 = 0;
    let mut target_rel: i128 = 0;

    while pos < body.len() {
        let action = read_bps_vlq(body, &mut pos)?;
        let command = action & 3;
        let length_u64 = (action >> 2)
            .checked_add(1)
            .ok_or_else(|| PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                detail: "BPS action length overflow".into(),
            })?;
        let length = usize::try_from(length_u64).map_err(|_| PatchError::MalformedPatch {
            format: PatchFormat::Bps,
            detail: "BPS action length overflows usize".into(),
        })?;
        let next_out_len = output
            .len()
            .checked_add(length)
            .filter(|&end| end <= target_len)
            .ok_or_else(|| PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                detail: format!(
                    "BPS action writes past declared target size ({target_len} bytes)"
                ),
            })?;

        match command {
            // SourceRead: copy `length` bytes from `source[output.len()..]`.
            0 => {
                let start = output.len();
                let end = next_out_len;
                let slice = source
                    .get(start..end)
                    .ok_or_else(|| PatchError::MalformedPatch {
                        format: PatchFormat::Bps,
                        detail: format!(
                            "BPS SourceRead range {start}..{end} exceeds source length {}",
                            source.len()
                        ),
                    })?;
                output.extend_from_slice(slice);
            }
            // TargetRead: copy `length` literal bytes from the patch stream.
            1 => {
                let end = pos
                    .checked_add(length)
                    .filter(|&end| end <= body.len())
                    .ok_or_else(|| PatchError::MalformedPatch {
                        format: PatchFormat::Bps,
                        detail: "BPS TargetRead extends past end of patch body".into(),
                    })?;
                output.extend_from_slice(&body[pos..end]);
                pos = end;
            }
            // SourceCopy: adjust signed `source_rel`, copy `length` bytes, advance `source_rel`.
            2 => {
                let delta = decode_bps_signed_delta(read_bps_vlq(body, &mut pos)?);
                source_rel =
                    source_rel
                        .checked_add(delta)
                        .ok_or_else(|| PatchError::MalformedPatch {
                            format: PatchFormat::Bps,
                            detail: "BPS SourceCopy offset overflow".into(),
                        })?;
                let end_rel = source_rel.checked_add(length as i128).ok_or_else(|| {
                    PatchError::MalformedPatch {
                        format: PatchFormat::Bps,
                        detail: "BPS SourceCopy end offset overflow".into(),
                    }
                })?;
                if source_rel < 0 || end_rel > source.len() as i128 {
                    return Err(PatchError::MalformedPatch {
                        format: PatchFormat::Bps,
                        detail: format!(
                            "BPS SourceCopy range {source_rel}..{end_rel} out of bounds for source length {}",
                            source.len()
                        ),
                    });
                }
                let start = source_rel as usize;
                let end = end_rel as usize;
                output.extend_from_slice(&source[start..end]);
                source_rel = end_rel;
            }
            // TargetCopy: adjust signed `target_rel`, copy byte-by-byte (allowing RLE overlap).
            3 => {
                let delta = decode_bps_signed_delta(read_bps_vlq(body, &mut pos)?);
                target_rel =
                    target_rel
                        .checked_add(delta)
                        .ok_or_else(|| PatchError::MalformedPatch {
                            format: PatchFormat::Bps,
                            detail: "BPS TargetCopy offset overflow".into(),
                        })?;
                if target_rel < 0 || target_rel >= output.len() as i128 {
                    return Err(PatchError::MalformedPatch {
                        format: PatchFormat::Bps,
                        detail: format!(
                            "BPS TargetCopy offset {target_rel} out of bounds for current output length {}",
                            output.len()
                        ),
                    });
                }
                let next_rel = target_rel.checked_add(length as i128).ok_or_else(|| {
                    PatchError::MalformedPatch {
                        format: PatchFormat::Bps,
                        detail: "BPS TargetCopy end offset overflow".into(),
                    }
                })?;
                let mut read_idx = target_rel as usize;
                output.reserve(length);
                for _ in 0..length {
                    // Invariant: `read_idx` started strictly below `output.len()`
                    // and advances by 1 per byte pushed, so `read_idx < output.len()`
                    // holds on every iteration including overlapping RLE runs.
                    let byte = output[read_idx];
                    output.push(byte);
                    read_idx += 1;
                }
                target_rel = next_rel;
            }
            _ => unreachable!("command masked to 2 bits"),
        }
    }

    if output.len() != target_len {
        return Err(PatchError::MalformedPatch {
            format: PatchFormat::Bps,
            detail: format!(
                "BPS action stream produced {} bytes, expected declared target size {target_len}",
                output.len()
            ),
        });
    }

    let actual_target_crc = crc32(&output);
    if actual_target_crc != expected_target_crc {
        return Err(PatchError::TargetChecksumMismatch {
            expected: expected_target_crc,
            actual: actual_target_crc,
        });
    }

    Ok(output)
}

/// Apply an IPS (`PATCH`..`EOF`) patch to `source`, supporting standard records,
/// RLE records, and the optional 3-byte truncation suffix, while strictly
/// enforcing stream bounds and `max_output_bytes`.
pub fn apply_ips(
    source: &[u8],
    patch: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<u8>, PatchError> {
    if !patch.starts_with(MAGIC_IPS) {
        return Err(detect_patch_format(patch).err().unwrap_or_else(|| {
            PatchError::MalformedPatch {
                format: PatchFormat::Ips,
                detail: "missing PATCH magic header".into(),
            }
        }));
    }
    if source.len() > max_output_bytes {
        return Err(PatchError::OutputExceedsLimit {
            target_bytes: source.len() as u64,
            limit_bytes: max_output_bytes,
        });
    }

    let mut output = source.to_vec();
    let mut pos = MAGIC_IPS.len();

    loop {
        let header = patch.get(pos..pos + 3).ok_or_else(|| PatchError::MalformedPatch {
            format: PatchFormat::Ips,
            detail: "truncated IPS patch: missing EOF sentinel".into(),
        })?;
        pos += 3;

        if header == IPS_EOF {
            let remaining = patch.len() - pos;
            return match remaining {
                0 => Ok(output),
                3 => {
                    let truncate_len = ((patch[pos] as usize) << 16)
                        | ((patch[pos + 1] as usize) << 8)
                        | (patch[pos + 2] as usize);
                    if truncate_len > max_output_bytes {
                        return Err(PatchError::OutputExceedsLimit {
                            target_bytes: truncate_len as u64,
                            limit_bytes: max_output_bytes,
                        });
                    }
                    if truncate_len > output.len() {
                        return Err(PatchError::MalformedPatch {
                            format: PatchFormat::Ips,
                            detail: format!(
                                "IPS truncation length {truncate_len} exceeds current output length {}",
                                output.len()
                            ),
                        });
                    }
                    output.truncate(truncate_len);
                    Ok(output)
                }
                _ => Err(PatchError::MalformedPatch {
                    format: PatchFormat::Ips,
                    detail: format!(
                        "unexpected {remaining} trailing bytes after IPS EOF sentinel (expected 0 or 3-byte truncation size)"
                    ),
                }),
            };
        }

        let offset =
            ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | (header[2] as usize);
        let size_bytes = patch
            .get(pos..pos + 2)
            .ok_or_else(|| PatchError::MalformedPatch {
                format: PatchFormat::Ips,
                detail: "truncated IPS record size field".into(),
            })?;
        pos += 2;
        let size = usize::from(u16::from_be_bytes([size_bytes[0], size_bytes[1]]));

        if size > 0 {
            let payload_end = pos
                .checked_add(size)
                .filter(|&end| end <= patch.len())
                .ok_or_else(|| PatchError::MalformedPatch {
                    format: PatchFormat::Ips,
                    detail: format!(
                        "truncated IPS record at offset {offset:#x}: need {size} payload bytes"
                    ),
                })?;
            let end = offset
                .checked_add(size)
                .ok_or_else(|| PatchError::OutputExceedsLimit {
                    target_bytes: u64::MAX,
                    limit_bytes: max_output_bytes,
                })?;
            if end > max_output_bytes {
                return Err(PatchError::OutputExceedsLimit {
                    target_bytes: end as u64,
                    limit_bytes: max_output_bytes,
                });
            }
            if end > output.len() {
                output.resize(end, 0);
            }
            output[offset..end].copy_from_slice(&patch[pos..payload_end]);
            pos = payload_end;
        } else {
            let rle = patch
                .get(pos..pos + 3)
                .ok_or_else(|| PatchError::MalformedPatch {
                    format: PatchFormat::Ips,
                    detail: format!("truncated IPS RLE record at offset {offset:#x}"),
                })?;
            pos += 3;
            let rle_len = usize::from(u16::from_be_bytes([rle[0], rle[1]]));
            let rle_value = rle[2];
            if rle_len == 0 {
                return Err(PatchError::MalformedPatch {
                    format: PatchFormat::Ips,
                    detail: format!("IPS RLE record at offset {offset:#x} has zero repeat length"),
                });
            }
            let end = offset
                .checked_add(rle_len)
                .ok_or_else(|| PatchError::OutputExceedsLimit {
                    target_bytes: u64::MAX,
                    limit_bytes: max_output_bytes,
                })?;
            if end > max_output_bytes {
                return Err(PatchError::OutputExceedsLimit {
                    target_bytes: end as u64,
                    limit_bytes: max_output_bytes,
                });
            }
            if end > output.len() {
                output.resize(end, 0);
            }
            output[offset..end].fill(rle_value);
        }
    }
}

/// Detect format and apply a BPS v1, IPS, or VCDIFF patch to raw bytes with
/// output cap `max_output_bytes`.
pub fn apply_patch_bytes(
    source: &[u8],
    patch: &[u8],
    max_output_bytes: usize,
) -> Result<(PatchFormat, Vec<u8>), PatchError> {
    let format = detect_patch_format(patch)?;
    let output = match format {
        PatchFormat::Bps => apply_bps(source, patch, max_output_bytes)?,
        PatchFormat::Ips => apply_ips(source, patch, max_output_bytes)?,
        PatchFormat::Vcdiff => apply_vcdiff(source, patch, max_output_bytes)?,
    };
    Ok((format, output))
}

/// Apply a BPS or IPS soft-patch in memory to an already-normalized big-endian
/// `.z64` ROM image, revalidate the derived cartridge image as canonical `.z64`,
/// and return the derived image together with its [`PatchProvenance`] receipt.
pub fn apply_soft_patch_to_image(
    source: &NormalizedRomImage,
    patch_bytes: &[u8],
) -> Result<PatchedRomImage, PatchError> {
    apply_soft_patch_to_image_with_cap(source, patch_bytes, MAX_ROM_BYTES)
}

pub(crate) fn apply_soft_patch_to_image_with_cap(
    source: &NormalizedRomImage,
    patch_bytes: &[u8],
    max_output_bytes: usize,
) -> Result<PatchedRomImage, PatchError> {
    let cap = max_output_bytes.min(MAX_ROM_BYTES);
    let (patch_format, derived_raw) = apply_patch_bytes(&source.bytes, patch_bytes, cap)?;

    // Reject patches that corrupt the canonical big-endian `.z64` header magic
    // before `normalize_rom_bytes` could reinterpret it as `.v64` or `.n64`.
    if derived_raw.len() >= 4 && derived_raw[..4] != MAGIC_Z64 {
        let magic = [derived_raw[0], derived_raw[1], derived_raw[2], derived_raw[3]];
        return Err(PatchError::InvalidDerivedRom {
            source: RomIntakeError::UnknownMagic { magic },
        });
    }

    // Patch lengths and checksums describe the exact output, including its tail.
    if !derived_raw.len().is_multiple_of(4) {
        return Err(PatchError::InvalidDerivedRom {
            source: RomIntakeError::NotWordAligned {
                len: derived_raw.len(),
            },
        });
    }
    let derived = normalize_rom_bytes(derived_raw)
        .map_err(|source| PatchError::InvalidDerivedRom { source })?;

    if derived.sha256 == source.sha256 {
        return Err(PatchError::NoOpPatch {
            format: patch_format,
            sha256: source.sha256.clone(),
        });
    }

    let provenance = PatchProvenance {
        source_order: source.source_order,
        source_sha256: source.sha256.clone(),
        source_crc32: crc32(&source.bytes),
        source_len: source.bytes.len(),
        patch_format,
        patch_sha256: sha256_hex(patch_bytes),
        patch_len: patch_bytes.len(),
        source_verified_by_patch: patch_format.verifies_source_checksum(),
        derived_sha256: derived.sha256.clone(),
        derived_crc32: crc32(&derived.bytes),
        derived_len: derived.bytes.len(),
    };

    Ok(PatchedRomImage {
        image: derived,
        provenance,
    })
}

/// Ingest a source ROM file (`.z64`, `.v64`, `.n64`, `.rom`, `.zip`, or `.gz`)
/// and a BPS/IPS soft-patch file from disk, normalize the source ROM to
/// canonical big-endian `.z64` in memory without modifying the source file on
/// disk, apply and validate the patch, and return the derived image + receipt.
pub fn ingest_patched_rom_files(
    rom_path: &Path,
    patch_path: &Path,
) -> Result<PatchedRomImage, PatchError> {
    let source = ingest_rom_file(rom_path)?;
    let patch_bytes = read_patch_file(patch_path)?;
    apply_soft_patch_to_image(&source, &patch_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn encode_bps_vlq(mut data: u64, out: &mut Vec<u8>) {
        loop {
            let x = (data & 0x7f) as u8;
            data >>= 7;
            if data == 0 {
                out.push(0x80 | x);
                break;
            }
            out.push(x);
            data -= 1;
        }
    }

    fn encode_bps_signed(delta: i64, out: &mut Vec<u8>) {
        let encoded = if delta < 0 {
            ((-delta) as u64) * 2 + 1
        } else {
            (delta as u64) * 2
        };
        encode_bps_vlq(encoded, out);
    }

    #[derive(Clone)]
    enum BpsAction<'a> {
        SourceRead(usize),
        TargetRead(&'a [u8]),
        SourceCopy { delta: i64, len: usize },
        TargetCopy { delta: i64, len: usize },
    }

    fn build_bps(
        source: &[u8],
        target: &[u8],
        metadata: &[u8],
        actions: &[BpsAction<'_>],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC_BPS1);
        encode_bps_vlq(source.len() as u64, &mut out);
        encode_bps_vlq(target.len() as u64, &mut out);
        encode_bps_vlq(metadata.len() as u64, &mut out);
        out.extend_from_slice(metadata);
        for action in actions {
            match action {
                BpsAction::SourceRead(len) => {
                    encode_bps_vlq(((*len as u64 - 1) << 2) | 0, &mut out);
                }
                BpsAction::TargetRead(bytes) => {
                    encode_bps_vlq(((bytes.len() as u64 - 1) << 2) | 1, &mut out);
                    out.extend_from_slice(bytes);
                }
                BpsAction::SourceCopy { delta, len } => {
                    encode_bps_vlq(((*len as u64 - 1) << 2) | 2, &mut out);
                    encode_bps_signed(*delta, &mut out);
                }
                BpsAction::TargetCopy { delta, len } => {
                    encode_bps_vlq(((*len as u64 - 1) << 2) | 3, &mut out);
                    encode_bps_signed(*delta, &mut out);
                }
            }
        }
        out.extend_from_slice(&crc32(source).to_le_bytes());
        out.extend_from_slice(&crc32(target).to_le_bytes());
        let patch_crc = crc32(&out);
        out.extend_from_slice(&patch_crc.to_le_bytes());
        out
    }

    fn build_ips(
        records: &[IpsRecord<'_>],
        truncate: Option<usize>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC_IPS);
        for rec in records {
            match rec {
                IpsRecord::Standard { offset, data } => {
                    out.push((offset >> 16) as u8);
                    out.push((offset >> 8) as u8);
                    out.push(*offset as u8);
                    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
                    out.extend_from_slice(data);
                }
                IpsRecord::Rle { offset, len, value } => {
                    out.push((offset >> 16) as u8);
                    out.push((offset >> 8) as u8);
                    out.push(*offset as u8);
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&(*len as u16).to_be_bytes());
                    out.push(*value);
                }
            }
        }
        out.extend_from_slice(IPS_EOF);
        if let Some(trunc) = truncate {
            out.push((trunc >> 16) as u8);
            out.push((trunc >> 8) as u8);
            out.push(trunc as u8);
        }
        out
    }

    enum IpsRecord<'a> {
        Standard { offset: usize, data: &'a [u8] },
        Rle { offset: usize, len: usize, value: u8 },
    }

    fn make_synthetic_z64(header_name: &[u8], body_seed: u8, len: usize) -> Vec<u8> {
        let mut rom = vec![body_seed; len];
        rom[0..4].copy_from_slice(&MAGIC_Z64);
        rom[0x20..0x34].fill(b' ');
        let copy_len = header_name.len().min(20);
        rom[0x20..0x20 + copy_len].copy_from_slice(&header_name[..copy_len]);
        rom
    }

    fn to_v64(z64: &[u8]) -> Vec<u8> {
        let mut out = z64.to_vec();
        for pair in out.as_chunks_mut::<2>().0 {
            pair.swap(0, 1);
        }
        out
    }

    fn to_n64(z64: &[u8]) -> Vec<u8> {
        let mut out = z64.to_vec();
        for word in out.as_chunks_mut::<4>().0 {
            word.reverse();
        }
        out
    }

    #[test]
    fn bps_vlq_roundtrips_boundary_values() {
        for &val in &[0u64, 1, 127, 128, 129, 255, 256, 16_384, 1_048_576, 67_108_864] {
            let mut buf = Vec::new();
            encode_bps_vlq(val, &mut buf);
            let mut pos = 0;
            assert_eq!(read_bps_vlq(&buf, &mut pos).unwrap(), val);
            assert_eq!(pos, buf.len());
        }
    }

    #[test]
    fn bps_applies_all_four_actions_including_overlapping_rle_target_copy_and_metadata() {
        let source = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();
        // Construct expected target exercising:
        // 1. SourceRead(4)         -> "0123"
        // 2. TargetRead("AB")      -> "AB"
        // 3. TargetCopy(delta=4, len=6) from offset 4 ("AB") -> overlapping RLE "ABABAB"!
        //    (target_rel starts at 0; +4 -> 4; reads output[4..10] byte-by-byte -> "ABABAB"; target_rel ends at 10)
        // 4. SourceCopy(delta=20, len=5) from source[20..25] -> "KLMNO" (source_rel becomes 25)
        // 5. SourceCopy(delta=-15, len=4) from source[10..14] -> "ABCD" (negative delta!)
        // 6. TargetCopy(delta=-10, len=4) from output[0..4] -> "0123" (negative delta!)
        let mut expected = Vec::new();
        expected.extend_from_slice(b"0123");
        expected.extend_from_slice(b"AB");
        expected.extend_from_slice(b"ABABAB");
        expected.extend_from_slice(b"KLMNO");
        expected.extend_from_slice(b"ABCD");
        expected.extend_from_slice(b"0123");

        let metadata = b"{\"author\":\"synthetic\",\"note\":\"skip-me\"}";
        let patch = build_bps(
            &source,
            &expected,
            metadata,
            &[
                BpsAction::SourceRead(4),
                BpsAction::TargetRead(b"AB"),
                BpsAction::TargetCopy { delta: 4, len: 6 },
                BpsAction::SourceCopy { delta: 20, len: 5 },
                BpsAction::SourceCopy { delta: -15, len: 4 },
                BpsAction::TargetCopy { delta: -10, len: 4 },
            ],
        );

        let actual = apply_bps(&source, &patch, MAX_ROM_BYTES).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn bps_rejects_corrupt_patch_crc_wrong_base_revision_bad_target_crc_and_output_cap() {
        let source = b"BASE_ROM_V1_0000".to_vec();
        let target = b"PATCHED_ROM_0000".to_vec();
        let valid = build_bps(&source, &target, b"", &[BpsAction::TargetRead(&target)]);

        // 1. Corrupt patch CRC-32 (flip a byte in the patch body without updating patch CRC).
        let mut corrupt_patch = valid.clone();
        corrupt_patch[8] ^= 0x01;
        assert!(matches!(
            apply_bps(&source, &corrupt_patch, MAX_ROM_BYTES),
            Err(PatchError::CorruptPatchChecksum {
                format: PatchFormat::Bps,
                ..
            })
        ));

        // 2. Wrong base ROM revision (same length, different bytes -> SourceChecksumMismatch).
        let wrong_rev = b"BASE_ROM_V2_0000";
        assert!(matches!(
            apply_bps(wrong_rev, &valid, MAX_ROM_BYTES),
            Err(PatchError::SourceChecksumMismatch { .. })
        ));

        // 3. Wrong base ROM size -> SourceSizeMismatch.
        let wrong_size = b"BASE_ROM_V1_0000_EXTRA";
        assert!(matches!(
            apply_bps(wrong_size, &valid, MAX_ROM_BYTES),
            Err(PatchError::SourceSizeMismatch { .. })
        ));

        // 4. Target CRC-32 mismatch (valid patch CRC-32, wrong declared target CRC-32).
        let mut bad_target_crc = valid.clone();
        let footer = bad_target_crc.len() - 12;
        bad_target_crc[footer + 4] ^= 0xFF;
        let new_patch_crc = crc32(&bad_target_crc[..bad_target_crc.len() - 4]);
        let end = bad_target_crc.len();
        bad_target_crc[end - 4..].copy_from_slice(&new_patch_crc.to_le_bytes());
        assert!(matches!(
            apply_bps(&source, &bad_target_crc, MAX_ROM_BYTES),
            Err(PatchError::TargetChecksumMismatch { .. })
        ));

        // 5. Output size cap exceeded.
        assert!(matches!(
            apply_bps(&source, &valid, 8),
            Err(PatchError::OutputExceedsLimit {
                target_bytes: 16,
                limit_bytes: 8
            })
        ));
    }

    #[test]
    fn bps_rejects_malformed_truncated_and_out_of_bounds_actions() {
        let source = b"01234567".to_vec();
        let target = b"01234567".to_vec();

        // Too short (< 16 bytes).
        assert!(matches!(
            apply_bps(&source, b"BPS1short", MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                ..
            })
        ));

        // TargetCopy pointing at unwritten byte (offset == output.len() == 0).
        let bad_target_copy =
            build_bps(&source, &target, b"", &[BpsAction::TargetCopy { delta: 0, len: 4 }]);
        assert!(matches!(
            apply_bps(&source, &bad_target_copy, MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                ..
            })
        ));

        // SourceCopy reading past source end.
        let bad_source_copy = build_bps(
            &source,
            &target,
            b"",
            &[BpsAction::SourceCopy { delta: 6, len: 4 }],
        );
        assert!(matches!(
            apply_bps(&source, &bad_source_copy, MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                ..
            })
        ));

        // Action stream ends early (only 4 of 8 target bytes produced).
        let short_stream = build_bps(&source, &target, b"", &[BpsAction::SourceRead(4)]);
        assert!(matches!(
            apply_bps(&source, &short_stream, MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Bps,
                ..
            })
        ));
    }

    #[test]
    fn ips_applies_standard_rle_extension_and_truncation_suffix() {
        let source = vec![0x11u8; 32];
        let patch = build_ips(
            &[
                IpsRecord::Standard {
                    offset: 4,
                    data: &[0xAA, 0xBB, 0xCC],
                },
                IpsRecord::Rle {
                    offset: 10,
                    len: 6,
                    value: 0xEE,
                },
                // Extend beyond original 32 bytes to 40 bytes.
                IpsRecord::Rle {
                    offset: 36,
                    len: 4,
                    value: 0x55,
                },
            ],
            None,
        );
        let out = apply_ips(&source, &patch, MAX_ROM_BYTES).unwrap();
        assert_eq!(out.len(), 40);
        assert_eq!(&out[0..4], &[0x11; 4]);
        assert_eq!(&out[4..7], &[0xAA, 0xBB, 0xCC]);
        assert_eq!(&out[10..16], &[0xEE; 6]);
        assert_eq!(&out[32..36], &[0x00; 4]);
        assert_eq!(&out[36..40], &[0x55; 4]);

        // Truncation suffix shrinks output to 20 bytes.
        let trunc_patch = build_ips(
            &[IpsRecord::Standard {
                offset: 0,
                data: &[0x99, 0x88],
            }],
            Some(20),
        );
        let truncated = apply_ips(&source, &trunc_patch, MAX_ROM_BYTES).unwrap();
        assert_eq!(truncated.len(), 20);
        assert_eq!(&truncated[0..2], &[0x99, 0x88]);
        assert_eq!(&truncated[2..20], &[0x11; 18]);
    }

    #[test]
    fn ips_rejects_malformed_truncated_trailing_garbage_zero_rle_and_output_cap() {
        let source = vec![0u8; 64];

        // Missing EOF sentinel.
        assert!(matches!(
            apply_ips(&source, b"PATCH\x00\x00\x00\x00\x02AB", MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Ips,
                ..
            })
        ));

        // Truncated payload inside standard record.
        assert!(matches!(
            apply_ips(&source, b"PATCH\x00\x00\x00\x00\x05AB", MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Ips,
                ..
            })
        ));

        // Zero-length RLE record.
        let zero_rle = build_ips(
            &[IpsRecord::Rle {
                offset: 0,
                len: 0,
                value: 0xFF,
            }],
            None,
        );
        assert!(matches!(
            apply_ips(&source, &zero_rle, MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Ips,
                ..
            })
        ));

        // Trailing garbage (2 bytes after EOF instead of 0 or 3).
        assert!(matches!(
            apply_ips(&source, b"PATCHEOF\x01\x02", MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Ips,
                ..
            })
        ));

        // Truncation suffix larger than current output length.
        let bad_trunc = build_ips(&[], Some(128));
        assert!(matches!(
            apply_ips(&source, &bad_trunc, MAX_ROM_BYTES),
            Err(PatchError::MalformedPatch {
                format: PatchFormat::Ips,
                ..
            })
        ));

        // Output cap exceeded by record write.
        let over_cap = build_ips(
            &[IpsRecord::Rle {
                offset: 100,
                len: 32,
                value: 0x77,
            }],
            None,
        );
        assert!(matches!(
            apply_ips(&source, &over_cap, 128),
            Err(PatchError::OutputExceedsLimit {
                target_bytes: 132,
                limit_bytes: 128
            })
        ));
    }

    #[test]
    fn detects_vcdiff_and_rejects_unsupported_patch_formats_with_actionable_diagnostics() {
        assert_eq!(
            detect_patch_format(b"\xD6\xC3\xC4\x00payload").unwrap(),
            PatchFormat::Vcdiff
        );
        assert!(!PatchFormat::Vcdiff.verifies_source_checksum());
        assert_eq!(PatchFormat::Vcdiff.to_string(), "VCDIFF");
        assert_eq!(PatchFormat::Vcdiff.token(), "vcdiff");
        assert_eq!(PatchFormat::from_token("vcdiff"), Some(PatchFormat::Vcdiff));
        assert!(matches!(
            detect_patch_format(b"\xD6\xC3\xC4\x01payload"),
            Err(PatchError::Vcdiff(VcdiffErrorDetail {
                reason: VcdiffReason::UnsupportedVersion,
                ..
            }))
        ));
        assert!(matches!(
            detect_patch_format(b"UPS1payload"),
            Err(PatchError::UnsupportedFormat { format: "UPS", .. })
        ));
        assert!(matches!(
            detect_patch_format(b"NOTAPATCH"),
            Err(PatchError::UnsupportedFormat {
                format: "unknown",
                ..
            })
        ));

        // Verify preview wording distinguishes VCDIFF from IPS when source_verified_by_patch=false.
        let vcdiff_prov = PatchProvenance {
            source_order: RomByteOrder::Z64,
            source_sha256: "0".repeat(64),
            source_crc32: 0,
            source_len: 4096,
            patch_format: PatchFormat::Vcdiff,
            patch_sha256: "1".repeat(64),
            patch_len: 16,
            source_verified_by_patch: false,
            derived_sha256: "2".repeat(64),
            derived_crc32: 1,
            derived_len: 4096,
        };
        let preview = vcdiff_prov.identity_preview();
        assert!(preview.contains("VCDIFF carries no base checksum"), "{preview}");
        assert!(!preview.contains("IPS"), "{preview}");
    }

    #[test]
    fn byte_swapped_v64_and_n64_sources_normalize_before_patching_and_stay_immutable_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let base_z64 = make_synthetic_z64(b"BASE SYNTHETIC", 0x10, 4096);
        let mut expected_z64 = base_z64.clone();
        expected_z64[0x20..0x34].fill(b' ');
        expected_z64[0x20..0x2F].copy_from_slice(b"PATCHED SYNTHET");
        expected_z64[0x100..0x110].fill(0xFE);

        // BPS patch built strictly against canonical big-endian .z64 bytes.
        let bps = build_bps(
            &base_z64,
            &expected_z64,
            b"synthetic-bps",
            &[
                BpsAction::SourceRead(0x20),
                BpsAction::TargetRead(&expected_z64[0x20..0x34]),
                BpsAction::SourceRead(0x100 - 0x34),
                BpsAction::TargetRead(&[0xFE]),
                BpsAction::TargetCopy { delta: 0x100, len: 15 },
                BpsAction::SourceRead(4096 - 0x110),
            ],
        );
        let ips = build_ips(
            &[
                IpsRecord::Standard {
                    offset: 0x20,
                    data: &expected_z64[0x20..0x34],
                },
                IpsRecord::Rle {
                    offset: 0x100,
                    len: 16,
                    value: 0xFE,
                },
            ],
            None,
        );

        let bps_path = dir.path().join("mod.bps");
        let ips_path = dir.path().join("mod.ips");
        fs::write(&bps_path, &bps).unwrap();
        fs::write(&ips_path, &ips).unwrap();

        let z64_path = dir.path().join("base.z64");
        let v64_bytes = to_v64(&base_z64);
        let v64_path = dir.path().join("base.v64");
        let n64_bytes = to_n64(&base_z64);
        let n64_path = dir.path().join("base.n64");
        fs::write(&z64_path, &base_z64).unwrap();
        fs::write(&v64_path, &v64_bytes).unwrap();
        fs::write(&n64_path, &n64_bytes).unwrap();

        let expected_source_sha = sha256_hex(&base_z64);
        let expected_derived_sha = sha256_hex(&expected_z64);
        assert_ne!(expected_source_sha, expected_derived_sha);

        for (rom_path, orig_bytes, order) in [
            (&z64_path, &base_z64, RomByteOrder::Z64),
            (&v64_path, &v64_bytes, RomByteOrder::V64),
            (&n64_path, &n64_bytes, RomByteOrder::N64),
        ] {
            for (patch_path, fmt, verified) in [
                (&bps_path, PatchFormat::Bps, true),
                (&ips_path, PatchFormat::Ips, false),
            ] {
                let res = ingest_patched_rom_files(rom_path, patch_path).unwrap();
                assert_eq!(res.image.bytes, expected_z64);
                assert_eq!(res.image.sha256, expected_derived_sha);
                assert_eq!(res.image.source_order, RomByteOrder::Z64);
                assert_eq!(res.image.header_title, "PATCHED SYNTHET");
                assert_eq!(res.provenance.source_order, order);
                assert_eq!(res.provenance.source_sha256, expected_source_sha);
                assert_eq!(res.provenance.derived_sha256, expected_derived_sha);
                assert_eq!(res.provenance.patch_format, fmt);
                assert_eq!(res.provenance.source_verified_by_patch, verified);
                assert!(res.provenance.is_identity_changed());
                let preview = res.provenance.identity_preview();
                assert!(preview.contains(&expected_source_sha), "{preview}");
                assert!(preview.contains(&expected_derived_sha), "{preview}");
                // Original ROM file on disk must remain 100% immutable!
                assert_eq!(fs::read(rom_path).unwrap(), *orig_bytes);
            }
        }
    }

    #[test]
    fn derived_rom_with_corrupted_header_magic_or_unaligned_size_is_rejected() {
        let base_z64 = make_synthetic_z64(b"VALID HEADER", 0x22, 4096);
        let source = normalize_rom_bytes(base_z64).unwrap();

        // IPS patch that corrupts big-endian magic into .v64 magic must fail
        // loudly instead of silently re-byte-swapping the patched ROM.
        let corrupt_magic = build_ips(
            &[IpsRecord::Standard {
                offset: 0,
                data: &[0x37, 0x80, 0x40, 0x12],
            }],
            None,
        );
        let corrupt_err = apply_soft_patch_to_image(&source, &corrupt_magic).unwrap_err();
        assert!(matches!(
            corrupt_err,
            PatchError::InvalidDerivedRom {
                source: RomIntakeError::UnknownMagic { .. }
            }
        ));
        let rendered = format!("{corrupt_err}");
        let rendered_dbg = format!("{corrupt_err:?}");
        // Diagnostics must never expose raw payload bytes from UnknownMagic in Display OR Debug.
        for forbidden in ["37", "80", "40", "12", "55", "128", "18"] {
            assert!(
                !rendered.contains(forbidden),
                "Display diagnostic leaked raw magic byte token `{forbidden}`: {rendered}"
            );
            assert!(
                !rendered_dbg.contains(forbidden),
                "Debug diagnostic leaked raw magic byte token `{forbidden}`: {rendered_dbg}"
            );
        }
        assert!(rendered_dbg.contains("<redacted>"), "{rendered_dbg}");

        // Also test arbitrary non-N64 magic bytes [0x9B, 0xFE, 0x71, 0x5C] in Display & Debug.
        let secret_magic = build_ips(
            &[IpsRecord::Standard {
                offset: 0,
                data: &[0x9B, 0xFE, 0x71, 0x5C],
            }],
            None,
        );
        let secret_err = apply_soft_patch_to_image(&source, &secret_magic).unwrap_err();
        let secret_disp = format!("{secret_err}").to_ascii_lowercase();
        let secret_dbg = format!("{secret_err:?}").to_ascii_lowercase();
        for forbidden in ["9b", "fe", "71", "5c", "155", "254", "113", "92"] {
            assert!(!secret_disp.contains(forbidden), "{secret_disp}");
            assert!(!secret_dbg.contains(forbidden), "{secret_dbg}");
        }

        // IPS truncation to non-4-byte-aligned size must fail revalidation.
        let unaligned = build_ips(&[], Some(4095));
        assert!(matches!(
            apply_soft_patch_to_image(&source, &unaligned),
            Err(PatchError::InvalidDerivedRom {
                source: RomIntakeError::NotWordAligned { len: 4095 }
            })
        ));
    }

    #[test]
    fn no_op_ips_and_bps_patches_are_rejected_to_protect_unpatched_save_storage() {
        let base_z64 = make_synthetic_z64(b"NOOP GUARD", 0x33, 4096);
        let source = normalize_rom_bytes(base_z64.clone()).unwrap();
        let source_sha = source.sha256.clone();

        // 1. Empty IPS patch (`PATCHEOF`).
        let empty_ips = build_ips(&[], None);
        assert!(matches!(
            apply_soft_patch_to_image(&source, &empty_ips),
            Err(PatchError::NoOpPatch {
                format: PatchFormat::Ips,
                ref sha256,
            }) if sha256 == &source_sha
        ));

        // 2. IPS patch writing byte-identical values at an offset.
        let identical_ips = build_ips(
            &[IpsRecord::Standard {
                offset: 0x20,
                data: &base_z64[0x20..0x2A],
            }],
            None,
        );
        assert!(matches!(
            apply_soft_patch_to_image(&source, &identical_ips),
            Err(PatchError::NoOpPatch {
                format: PatchFormat::Ips,
                ref sha256,
            }) if sha256 == &source_sha
        ));

        // 3. Byte-identical BPS patch (`SourceRead` over the entire ROM).
        let identical_bps = build_bps(
            &base_z64,
            &base_z64,
            b"",
            &[BpsAction::SourceRead(base_z64.len())],
        );
        assert!(matches!(
            apply_soft_patch_to_image(&source, &identical_bps),
            Err(PatchError::NoOpPatch {
                format: PatchFormat::Bps,
                ref sha256,
            }) if sha256 == &source_sha
        ));
    }

    #[cfg(unix)]
    #[test]
    fn read_patch_file_rejects_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("trap.bps");
        let cpath = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `cpath` is a valid NUL-terminated path in a test-owned tempdir.
        let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        assert!(matches!(
            read_patch_file(&fifo),
            Err(PatchError::NotRegularFile { .. })
        ));
    }
}
