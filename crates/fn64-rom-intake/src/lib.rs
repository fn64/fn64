//! Clean-room N64 ROM intake, byte-order normalization, archive extraction,
//! Shift-JIS + NFKC header decoding, and canonical ROM cache management.
//!
//! Supported inputs:
//! - Raw N64 cartridge images (`.z64` big-endian, `.v64` halfword-swapped,
//!   `.n64` word-reversed, `.rom` auto-detected by N64 header magic).
//! - Single-ROM `.zip` archives (Stored / Deflate, ignoring `__MACOSX/` and
//!   `._*` AppleDouble entries, verifying CRC-32).
//! - `.gz` compressed ROM images.
//!
//! Security & hygiene invariants:
//! - Non-blocking `O_NONBLOCK` regular-file check on Unix (rejects FIFOs,
//!   devices, sockets, and directories before reading).
//! - Hard 128 MiB decompressed byte ceiling ([`MAX_ROM_BYTES`]) enforced during
//!   streaming decompression so zip/gzip bombs fail immediately.
//! - Canonical cached copies live at `<roms_dir>/<sha256>.z64`, installed
//!   atomically via temp-file + `sync_all` + rename + directory fsync.

mod archive;
mod fingerprint;
mod header;
mod patch;
pub mod stack;

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fn64_title::{
    is_valid_sha256_hex, sha256_hex, AcceptedRomInput, RomTransform, TitleManifest,
};

/// IEEE CRC-32 of the uncompressed bytes of a ZIP member.
pub fn zip_crc32(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

pub use archive::inspection::{
    validate_m3_relative_path, BoundedZipArchive, RelativePathError, ZipInspectionError,
    ZipInspectionLimits, ZipMemberRecord, MAX_REL_PATH_BYTES, MAX_REL_PATH_COMPONENTS,
    MAX_ZIP_CENTRAL_DIR_BYTES, MAX_ZIP_CONTAINER_BYTES, MAX_ZIP_EXPANSION_RATIO,
    MAX_ZIP_MEMBER_BYTES, MAX_ZIP_RECORDS, MAX_ZIP_TOTAL_EXPANDED_BYTES,
};
pub use fingerprint::{fingerprint_rom_file, RomFingerprint};
pub use header::decode_n64_header_title;
pub use patch::{
    apply_bps, apply_ips, apply_patch_bytes, apply_soft_patch_to_image, apply_vcdiff,
    detect_patch_format, ingest_patched_rom_files, read_patch_file, PatchError, PatchFormat,
    PatchProvenance, PatchedRomImage, VcdiffErrorDetail, VcdiffReason, VcdiffSection,
    MAX_PATCH_BYTES,
};
pub use stack::{
    apply_patch_stack, PatchStackError, PatchStackLimits, PatchStackResult, PatchStackRunner,
    PatchStackStep, PatchStackStepReceipt, DEFAULT_MAX_STACK_OUTPUT_BYTES,
    DEFAULT_MAX_STACK_PATCHES, DEFAULT_MAX_STACK_PATCH_BYTES,
};

/// Hard decompressed ceiling: 128 MiB including expanded cartridges.
pub const MAX_ROM_BYTES: usize = 128 * 1024 * 1024;

const MAX_CONTAINER: usize = MAX_ROM_BYTES + 1024 * 1024;
const CHUNK: usize = 64 * 1024;

const MAGIC_Z64: [u8; 4] = [0x80, 0x37, 0x12, 0x40];
const MAGIC_V64: [u8; 4] = [0x37, 0x80, 0x40, 0x12];
const MAGIC_N64: [u8; 4] = [0x40, 0x12, 0x37, 0x80];
const MAGIC_ZIP: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];
const MAGIC_GZIP: [u8; 2] = [0x1F, 0x8B];
const MAGIC_7Z: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

/// Byte order of the original user-supplied ROM before normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RomByteOrder {
    /// Native big-endian (`.z64`, `80 37 12 40`).
    Z64,
    /// Byte-swapped 16-bit halfwords (`.v64`, `37 80 40 12`).
    V64,
    /// Word-reversed little-endian (`.n64`, `40 12 37 80`).
    N64,
}

impl fmt::Display for RomByteOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Z64 => "z64",
            Self::V64 => "v64",
            Self::N64 => "n64",
        })
    }
}

/// Canonical big-endian N64 ROM image produced by intake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedRomImage {
    pub source_order: RomByteOrder,
    /// Lowercase 64-hex SHA-256 of canonical big-endian [`Self::bytes`].
    pub sha256: String,
    /// Shift-JIS + NFKC decoded 20-byte N64 header title (`0x20..0x34`).
    pub header_title: String,
    /// Canonical big-endian `.z64` cartridge bytes.
    pub bytes: Vec<u8>,
}

/// Outcome of validating and caching a ROM against a compiled [`TitleManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedRomResult {
    pub cached_path: PathBuf,
    pub sha256: String,
    pub source_order: RomByteOrder,
    pub header_title: String,
    pub accepted: AcceptedRomInput,
}

/// Loud intake failure with actionable diagnostic text.
///
/// Implements [`fmt::Debug`] manually so [`Self::UnknownMagic`] never prints
/// raw ROM or derived-image payload bytes in either `Display` or `Debug` logs.
#[derive(thiserror::Error)]
pub enum RomIntakeError {
    #[error("failed to read {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("refusing non-regular file {} (FIFOs, devices, sockets, and directories are not allowed)", path.display())]
    NotRegularFile { path: PathBuf },
    #[error("{context} exceeds the {limit_bytes}-byte intake ceiling")]
    ExceedsSizeLimit { limit_bytes: usize, context: String },
    #[error("ROM is too small ({len} bytes; N64 header requires at least 64 bytes)")]
    TooSmall { len: usize },
    #[error("ROM length ({len} bytes) is not 4-byte word aligned")]
    NotWordAligned { len: usize },
    #[error("unrecognized N64 ROM magic (expected .z64, .v64, or .n64 header)")]
    UnknownMagic { magic: [u8; 4] },
    #[error("No N64 ROM found in this ZIP.")]
    ArchiveEmpty,
    #[error("This ZIP has {} ROMs. Choose a ZIP with one game or open a ROM directly.", .entries.len())]
    AmbiguousArchive { entries: Vec<String> },
    #[error("archive is corrupt or unsupported: {0}")]
    ArchiveCorrupt(String),
    #[error("archive format `.{format}` is not supported yet ({hint})")]
    UnsupportedArchiveFormat {
        format: &'static str,
        hint: &'static str,
    },
    #[error("ROM rejected by title manifest: {0}")]
    ManifestRejected(String),
    #[error("cached ROM {} failed integrity check: {reason}", path.display())]
    CachedRomCorrupt { path: PathBuf, reason: String },
}

impl fmt::Debug for RomIntakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => f
                .debug_struct("Io")
                .field("path", path)
                .field("source", source)
                .finish(),
            Self::NotRegularFile { path } => f
                .debug_struct("NotRegularFile")
                .field("path", path)
                .finish(),
            Self::ExceedsSizeLimit {
                limit_bytes,
                context,
            } => f
                .debug_struct("ExceedsSizeLimit")
                .field("limit_bytes", limit_bytes)
                .field("context", context)
                .finish(),
            Self::TooSmall { len } => f.debug_struct("TooSmall").field("len", len).finish(),
            Self::NotWordAligned { len } => {
                f.debug_struct("NotWordAligned").field("len", len).finish()
            }
            Self::UnknownMagic { .. } => f
                .debug_struct("UnknownMagic")
                .field("magic", &"<redacted>")
                .finish(),
            Self::ArchiveEmpty => f.write_str("ArchiveEmpty"),
            Self::AmbiguousArchive { entries } => f
                .debug_struct("AmbiguousArchive")
                .field("entries", entries)
                .finish(),
            Self::ArchiveCorrupt(msg) => f.debug_tuple("ArchiveCorrupt").field(msg).finish(),
            Self::UnsupportedArchiveFormat { format, hint } => f
                .debug_struct("UnsupportedArchiveFormat")
                .field("format", format)
                .field("hint", hint)
                .finish(),
            Self::ManifestRejected(msg) => f.debug_tuple("ManifestRejected").field(msg).finish(),
            Self::CachedRomCorrupt { path, reason } => f
                .debug_struct("CachedRomCorrupt")
                .field("path", path)
                .field("reason", reason)
                .finish(),
        }
    }
}

fn validate_length(len: usize) -> Result<(), RomIntakeError> {
    if len < 0x40 {
        return Err(RomIntakeError::TooSmall { len });
    }
    if len > MAX_ROM_BYTES {
        return Err(RomIntakeError::ExceedsSizeLimit {
            limit_bytes: MAX_ROM_BYTES,
            context: "ROM image".into(),
        });
    }
    Ok(())
}

fn normalized_length(len: usize, order: RomByteOrder) -> Result<usize, RomIntakeError> {
    if order != RomByteOrder::Z64 && !len.is_multiple_of(4) {
        return Err(RomIntakeError::NotWordAligned { len });
    }
    Ok(len.next_multiple_of(4))
}

fn byte_order(magic: [u8; 4]) -> Result<RomByteOrder, RomIntakeError> {
    match magic {
        MAGIC_Z64 => Ok(RomByteOrder::Z64),
        MAGIC_V64 => Ok(RomByteOrder::V64),
        MAGIC_N64 => Ok(RomByteOrder::N64),
        _ => Err(RomIntakeError::UnknownMagic { magic }),
    }
}

fn normalize_words(raw: &mut [u8], order: RomByteOrder) {
    match order {
        RomByteOrder::Z64 => {}
        RomByteOrder::V64 => raw.chunks_exact_mut(2).for_each(<[u8]>::reverse),
        RomByteOrder::N64 => raw.chunks_exact_mut(4).for_each(<[u8]>::reverse),
    }
}

fn is_zip(raw: &[u8]) -> bool {
    raw.starts_with(&MAGIC_ZIP) || raw.starts_with(b"PK\x05\x06")
}

/// Normalize raw N64 ROM bytes (`.z64`, `.v64`, or `.n64`) to canonical
/// big-endian `.z64`, compute SHA-256, and decode the Shift-JIS + NFKC header
/// title. A partial final big-endian word is zero-filled before hashing.
/// Swapped input must already consist of complete words.
pub fn normalize_rom_bytes(mut raw: Vec<u8>) -> Result<NormalizedRomImage, RomIntakeError> {
    validate_length(raw.len())?;
    let source_order = byte_order(raw[..4].try_into().unwrap())?;
    raw.resize(normalized_length(raw.len(), source_order)?, 0);
    normalize_words(&mut raw, source_order);
    let sha256 = sha256_hex(&raw);
    let header_title = decode_n64_header_title(&raw[0x20..0x34]);
    Ok(NormalizedRomImage {
        source_order,
        sha256,
        header_title,
        bytes: raw,
    })
}

/// Ingest a ROM file from disk (raw `.z64`/`.v64`/`.n64`/`.rom`, `.zip`, or
/// `.gz`) using non-blocking regular-file verification and a hard 128 MiB
/// ceiling.
pub fn ingest_rom_file(path: &Path) -> Result<NormalizedRomImage, RomIntakeError> {
    ingest_rom_payload(read_rom_file(path)?)
}

/// Read bounded file bytes before normalization, for raw file provenance.
pub fn read_rom_file(path: &Path) -> Result<Vec<u8>, RomIntakeError> {
    let file = archive::open_regular_file_nonblocking(path)?;
    // Raw container cap: a Stored ZIP of a 128 MiB ROM adds at most a few KiB of
    // headers; allow 129 MiB on the outer container while strictly enforcing
    // 128 MiB on the extracted ROM image.
    archive::read_file_bounded(file, path, MAX_CONTAINER)
}

/// Ingest an in-memory ROM or archive payload (raw `.z64`/`.v64`/`.n64`,
/// `.zip`, or `.gz`).
pub fn ingest_rom_payload(raw: Vec<u8>) -> Result<NormalizedRomImage, RomIntakeError> {
    if raw.starts_with(&MAGIC_7Z) {
        return Err(RomIntakeError::UnsupportedArchiveFormat {
            format: "7z",
            hint: "Extract the .7z first, then open the ROM or a single-game ZIP.",
        });
    }
    let rom_bytes = if is_zip(&raw) {
        archive::extract_zip_rom(&raw)?
    } else if raw.starts_with(&MAGIC_GZIP) {
        archive::extract_gzip(&raw, MAX_ROM_BYTES)?
    } else {
        raw
    };
    normalize_rom_bytes(rom_bytes)
}

/// Canonical ROM cache path: `<roms_dir>/<sha256>.z64`.
///
/// Panics loudly if `sha256` is not 64 lowercase ASCII hex digits.
pub fn cached_rom_path(roms_dir: &Path, sha256: &str) -> PathBuf {
    assert!(
        is_valid_sha256_hex(sha256),
        "cached_rom_path: invalid ROM SHA-256 {sha256:?} (expected 64 lowercase hex digits)"
    );
    roms_dir.join(format!("{sha256}.z64"))
}

/// Atomically install canonical `.z64` bytes at `<roms_dir>/<sha256>.z64`.
pub fn write_cached_rom_atomic(
    roms_dir: &Path,
    sha256: &str,
    canonical_z64: &[u8],
) -> Result<PathBuf, RomIntakeError> {
    let dst = cached_rom_path(roms_dir, sha256);
    fs::create_dir_all(roms_dir).map_err(|source| RomIntakeError::Io {
        path: roms_dir.to_path_buf(),
        source,
    })?;
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (tmp, mut file) = loop {
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = roms_dir.join(format!(".{sha256}.{}.{serial}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(RomIntakeError::Io { path: tmp, source });
            }
        }
    };
    let write_res = file
        .write_all(canonical_z64)
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(RomIntakeError::Io { path: tmp, source });
    }
    if let Err(source) = fs::rename(&tmp, &dst) {
        let _ = fs::remove_file(&tmp);
        return Err(RomIntakeError::Io { path: dst, source });
    }
    archive::sync_dir(roms_dir);
    Ok(dst)
}

/// Ingest a user-supplied ROM file, verify it against `manifest`'s accepted
/// inputs (rejecting mismatched ROMs and ineligible decomp titles), and cache
/// the canonical `.z64` image at `<roms_dir>/<sha256>.z64`.
pub fn ingest_rom_for_manifest(
    path: &Path,
    roms_dir: &Path,
    manifest: &TitleManifest,
) -> Result<LinkedRomResult, RomIntakeError> {
    manifest
        .validate_structure()
        .map_err(|e| RomIntakeError::ManifestRejected(e.to_string()))?;
    let image = ingest_rom_file(path)?;
    let accepted = manifest
        .match_accepted_input(&image.sha256)
        .map_err(RomIntakeError::ManifestRejected)?;
    match accepted.transform {
        RomTransform::Identity => {
            if image.sha256 != manifest.normalized_rom_sha256 {
                return Err(RomIntakeError::ManifestRejected(format!(
                    "identity input {} does not match runtime manifest ROM {}",
                    image.sha256, manifest.normalized_rom_sha256
                )));
            }
        }
        RomTransform::CleanRoomTransform(id) => {
            return Err(RomIntakeError::ManifestRejected(format!(
                "clean-room ROM transform {id:?} is declared by {:?} but not implemented in fn64-rom-intake yet",
                manifest.title
            )));
        }
        RomTransform::IneligibleForRetailLinker(reason) => {
            return Err(RomIntakeError::ManifestRejected(reason.to_owned()));
        }
    }
    let cached_path =
        write_cached_rom_atomic(roms_dir, manifest.normalized_rom_sha256, &image.bytes)?;
    Ok(LinkedRomResult {
        cached_path,
        sha256: image.sha256,
        source_order: image.source_order,
        header_title: image.header_title,
        accepted,
    })
}

/// Check whether `<roms_dir>/<manifest.normalized_rom_sha256>.z64` already
/// exists as a raw canonical `.z64` file matching `manifest.normalized_rom_sha256`.
pub fn find_verified_cached_rom(
    roms_dir: &Path,
    manifest: &TitleManifest,
) -> Result<Option<PathBuf>, RomIntakeError> {
    manifest
        .validate_structure()
        .map_err(|e| RomIntakeError::ManifestRejected(e.to_string()))?;
    let path = cached_rom_path(roms_dir, manifest.normalized_rom_sha256);
    if !path.try_exists().map_err(|source| RomIntakeError::Io {
        path: path.clone(),
        source,
    })? {
        return Ok(None);
    }
    // Cached ROMs must be raw canonical `.z64` bytes (never archives).
    let file = archive::open_regular_file_nonblocking(&path)?;
    let raw = archive::read_file_bounded(file, &path, MAX_ROM_BYTES)?;
    if !raw.len().is_multiple_of(4) {
        return Err(RomIntakeError::CachedRomCorrupt {
            path,
            reason: "canonical image has a partial final word".into(),
        });
    }
    let image = normalize_rom_bytes(raw).map_err(|err| RomIntakeError::CachedRomCorrupt {
        path: path.clone(),
        reason: err.to_string(),
    })?;
    if image.source_order != RomByteOrder::Z64 {
        return Err(RomIntakeError::CachedRomCorrupt {
            path,
            reason: format!(
                "expected canonical .z64 byte order, found {}",
                image.source_order
            ),
        });
    }
    if image.sha256 != manifest.normalized_rom_sha256 {
        return Err(RomIntakeError::CachedRomCorrupt {
            path,
            reason: format!(
                "SHA-256 mismatch (expected {}, got {})",
                manifest.normalized_rom_sha256, image.sha256
            ),
        });
    }
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_title::{CartridgeSaveChip, RomTransform, TvType};

    fn make_synthetic_z64(header_name: &[u8], body_seed: u8) -> Vec<u8> {
        let mut rom = vec![body_seed; 4096];
        rom[0..4].copy_from_slice(&MAGIC_Z64);
        rom[0x20..0x34].fill(b' ');
        let len = header_name.len().min(20);
        rom[0x20..0x20 + len].copy_from_slice(&header_name[..len]);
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
    fn normalizes_z64_v64_n64_and_rom_to_identical_sha256() {
        let z64 = make_synthetic_z64(b"SYNTHETIC TITLE", 0x5A);
        let v64 = to_v64(&z64);
        let n64 = to_n64(&z64);

        let a = normalize_rom_bytes(z64.clone()).unwrap();
        let b = normalize_rom_bytes(v64).unwrap();
        let c = normalize_rom_bytes(n64).unwrap();

        assert_eq!(a.source_order, RomByteOrder::Z64);
        assert_eq!(b.source_order, RomByteOrder::V64);
        assert_eq!(c.source_order, RomByteOrder::N64);
        assert_eq!(a.sha256, b.sha256);
        assert_eq!(a.sha256, c.sha256);
        assert_eq!(a.bytes, b.bytes);
        assert_eq!(a.bytes, c.bytes);
        assert_eq!(a.header_title, "SYNTHETIC TITLE");
    }

    #[test]
    fn ingests_zip_ignoring_macosx_and_appledouble_junk_and_gzip() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let z64 = make_synthetic_z64(b"ARCHIVE RACE 64", 0x33);
        let v64 = to_v64(&z64);
        let expected_sha = sha256_hex(&z64);

        // ZIP with __MACOSX/ and ._ AppleDouble junk + Deflated .v64
        let zip_bytes = archive::build_test_zip(&[
            ("__MACOSX/._game.v64", b"apple-junk", 0),
            ("._game.v64", b"more-junk", 0),
            ("readme.txt", b"not a rom", 0),
            ("subdir/game.v64", &v64, 8),
        ])
        .unwrap();
        let from_zip = ingest_rom_payload(zip_bytes).unwrap();
        assert_eq!(from_zip.sha256, expected_sha);
        assert_eq!(from_zip.source_order, RomByteOrder::V64);
        assert_eq!(from_zip.header_title, "ARCHIVE RACE 64");

        // Gzipped .n64
        let n64 = to_n64(&z64);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&n64).unwrap();
        let gz_bytes = gz.finish().unwrap();
        let from_gz = ingest_rom_payload(gz_bytes).unwrap();
        assert_eq!(from_gz.sha256, expected_sha);
        assert_eq!(from_gz.source_order, RomByteOrder::N64);
    }

    #[test]
    fn unaligned_archive_uses_magic_before_padding_and_hashing() {
        let mut rom = make_synthetic_z64(b"PARTIAL WORD", 0);
        rom.push(0xab);
        let zip = archive::build_test_zip(&[("image.z64", &rom, 8)]).unwrap();
        let image = ingest_rom_payload(zip).unwrap();
        rom.extend_from_slice(&[0; 3]);
        assert_eq!(image.bytes, rom);
        assert_eq!(image.sha256, sha256_hex(&rom));
        rom.pop();
        rom[..4].fill(0);
        assert!(matches!(
            normalize_rom_bytes(rom),
            Err(RomIntakeError::UnknownMagic { .. })
        ));
    }

    #[test]
    fn rejects_zip_bomb_and_gzip_bomb_above_the_rom_ceiling() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        // Highly compressible 129 MiB zero stream -> tiny gzip bomb.
        let mut gz = GzEncoder::new(Vec::new(), Compression::best());
        let block = vec![0u8; 1024 * 1024];
        for _ in 0..=MAX_ROM_BYTES / block.len() {
            gz.write_all(&block).unwrap();
        }
        let gz_bomb = gz.finish().unwrap();
        assert!(
            gz_bomb.len() < 256 * 1024,
            "bomb should be tiny compressed ({} bytes)",
            gz_bomb.len()
        );
        let err = ingest_rom_payload(gz_bomb).unwrap_err();
        assert!(
            matches!(err, RomIntakeError::ExceedsSizeLimit { .. }),
            "expected ExceedsSizeLimit, got {err:?}"
        );

        // Over-limit Deflated ZIP bomb with FORGED declared size (4 KiB in headers)
        // so the streaming expansion ceiling itself is proven!
        let big = vec![0u8; MAX_ROM_BYTES + 1];
        let forged_zip_bomb =
            archive::build_test_zip_with_options(&[("bomb.z64", &big, 8)], false, Some(4096))
                .unwrap();
        let err = ingest_rom_payload(forged_zip_bomb).unwrap_err();
        assert!(
            matches!(err, RomIntakeError::ExceedsSizeLimit { .. }),
            "forged-header ZIP bomb must hit streaming ExceedsSizeLimit, got {err:?}"
        );
    }

    #[test]
    fn ingests_data_descriptor_zip_like_macos_finder_compress() {
        let z64 = make_synthetic_z64(b"FINDER ZIP 64", 0x44);
        let expected_sha = sha256_hex(&z64);
        let zip_bytes =
            archive::build_test_zip_with_options(&[("game.z64", &z64, 8)], true, None).unwrap();
        let image = ingest_rom_payload(zip_bytes).unwrap();
        assert_eq!(image.sha256, expected_sha);
        assert_eq!(image.header_title, "FINDER ZIP 64");
    }

    #[test]
    fn unimplemented_clean_room_transform_fails_loudly_without_caching() {
        let tmp = tempfile::tempdir().unwrap();
        let roms_dir = tmp.path().join("roms");
        let z64 = make_synthetic_z64(b"RETAIL INPUT", 0x22);
        let rom_path = tmp.path().join("retail.z64");
        fs::write(&rom_path, &z64).unwrap();

        let input_sha: &'static str = Box::leak(sha256_hex(&z64).into_boxed_str());
        let runtime_sha = "e1e2e3e4e5e6e7e8e9eaebecedeeeff0e1e2e3e4e5e6e7e8e9eaebecedeeeff0";
        let inputs: &'static [AcceptedRomInput] = Box::leak(Box::new([AcceptedRomInput {
            normalized_sha256: input_sha,
            transform: RomTransform::CleanRoomTransform("yaz0-decompress-v1"),
        }]));
        let manifest = TitleManifest {
            title: "Transform Test",
            normalized_rom_sha256: runtime_sha,
            boot_context_sha256: None,
            video_profile_id: None,
            save_chip: CartridgeSaveChip::SramBanked,
            cart_handle_vram: None,
            resident_sections: None,
            tv_standard: TvType::Ntsc,
            port_count: 4,
            accepted_inputs: inputs,
        };
        let err = ingest_rom_for_manifest(&rom_path, &roms_dir, &manifest).unwrap_err();
        assert!(
            matches!(err, RomIntakeError::ManifestRejected(ref msg) if msg.contains("yaz0-decompress-v1")),
            "expected loud refusal for unimplemented transform, got {err:?}"
        );
        assert!(!roms_dir.exists(), "must not cache untransformed bytes");
    }

    #[test]
    fn rejects_ambiguous_multi_rom_zip_and_7z_loudly() {
        let rom_a = make_synthetic_z64(b"GAME A", 1);
        let rom_b = make_synthetic_z64(b"GAME B", 2);
        let multi = archive::build_test_zip(&[("a.z64", &rom_a, 0), ("b.z64", &rom_b, 0)]).unwrap();
        assert!(matches!(
            ingest_rom_payload(multi),
            Err(RomIntakeError::AmbiguousArchive { .. })
        ));

        let fake_7z = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0x00, 0x04];
        assert!(matches!(
            ingest_rom_payload(fake_7z.to_vec()),
            Err(RomIntakeError::UnsupportedArchiveFormat { format: "7z", .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("trap.z64");
        let cpath = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        let err = ingest_rom_file(&fifo).unwrap_err();
        assert!(
            matches!(err, RomIntakeError::NotRegularFile { .. }),
            "expected NotRegularFile for FIFO, got {err:?}"
        );
    }

    #[test]
    fn ingest_for_manifest_caches_canonical_z64_and_rejects_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let roms_dir = tmp.path().join("roms");
        let mut z64 = make_synthetic_z64(&[0xCA, 0xDF, 0xB0, 0xCC, 0xAA, 0xB8, 0xC4], 0x77);
        *z64.last_mut().unwrap() = 0;
        let v64 = to_v64(&z64);
        let v64_path = tmp.path().join("user_drop.v64");
        fs::write(&v64_path, &v64).unwrap();

        let sha: &'static str = Box::leak(sha256_hex(&z64).into_boxed_str());
        let inputs: &'static [AcceptedRomInput] = Box::leak(Box::new([AcceptedRomInput {
            normalized_sha256: sha,
            transform: RomTransform::Identity,
        }]));
        let manifest = TitleManifest {
            title: "Synthetic Cached Game",
            normalized_rom_sha256: sha,
            boot_context_sha256: None,
            video_profile_id: None,
            save_chip: CartridgeSaveChip::SramBanked,
            cart_handle_vram: None,
            resident_sections: None,
            tv_standard: TvType::Ntsc,
            port_count: 4,
            accepted_inputs: inputs,
        };

        assert_eq!(find_verified_cached_rom(&roms_dir, &manifest).unwrap(), None);

        let linked = ingest_rom_for_manifest(&v64_path, &roms_dir, &manifest).unwrap();
        assert_eq!(linked.sha256, sha);
        assert_eq!(linked.source_order, RomByteOrder::V64);
        assert_eq!(linked.header_title, "パーフェクト");
        assert_eq!(linked.cached_path, cached_rom_path(&roms_dir, sha));
        assert_eq!(fs::read(&linked.cached_path).unwrap(), z64);

        assert_eq!(
            find_verified_cached_rom(&roms_dir, &manifest).unwrap(),
            Some(linked.cached_path.clone())
        );

        // Wrong ROM is rejected loudly.
        let wrong_path = tmp.path().join("wrong.z64");
        fs::write(&wrong_path, make_synthetic_z64(b"OTHER", 0xEE)).unwrap();
        assert!(matches!(
            ingest_rom_for_manifest(&wrong_path, &roms_dir, &manifest),
            Err(RomIntakeError::ManifestRejected(_))
        ));

        // Intake could reconstruct this byte, but a canonical cache may not.
        fs::write(&linked.cached_path, &z64[..z64.len() - 1]).unwrap();
        assert!(matches!(
            find_verified_cached_rom(&roms_dir, &manifest),
            Err(RomIntakeError::CachedRomCorrupt { .. })
        ));

        // Corrupted cache file is caught loudly.
        let mut corrupt = z64;
        corrupt[100] ^= 0xFF;
        fs::write(&linked.cached_path, corrupt).unwrap();
        assert!(matches!(
            find_verified_cached_rom(&roms_dir, &manifest),
            Err(RomIntakeError::CachedRomCorrupt { .. })
        ));
    }
}
