//! Clean-room bounded pure-Rust ZIP / `.rtz` archive reader for Presentation-only
//! community texture packs.
//!
//! ## Clean-room provenance
//! - Framing: PKWARE APPNOTE sec. 4.3-4.5 (Stored=0, raw Deflate=8 via locked
//!   `flate2` + `crc32fast`, and Zstandard=93 via fn64's clean-room RFC 8878
//!   decoder in `zstd_decode.rs`, plus optional ZIP64 EOCD/extra fields).
//!
//! ## Security & resource invariants
//! - Indexes ONLY the Central Directory on open (never loads full multi-GB packs
//!   into RAM); individual textures stream lazily off the render thread.
//! - Rejects zip-slip path traversal (`..`, absolute `/`, leading `\`, drive
//!   prefixes like `C:`, NUL bytes), Unix symlinks, encrypted entries,
//!   multi-disk archives, and unsupported compression methods loudly.
//! - Enforces entry count (`65,536`), central-directory (`16 MiB`), and total
//!   decompressed byte (`4 GiB`) safety caps on open; enforces the per-entry
//!   decompressed byte (`64 MiB`) cap on read (`read_entry_bytes` /
//!   `read_entry_prefix`) so unused sidecar blobs such as
//!   `rt64-low-mip-cache.bin` do not block opening valid packs, alongside
//!   streamed `cap + 1` deflate sentinels and full CRC-32 verification.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;

use super::zstd_decode::{decode_zstd_prefix, decode_zstd_to_vec};
use super::{TexturePackError, MAX_OVERRIDE_FILE_BYTES};

const ZIP_LFH_SIG: u32 = 0x0403_4B50;
const ZIP_CDH_SIG: u32 = 0x0201_4B50;
const ZIP_EOCD_SIG: u32 = 0x0605_4B50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4B50;
const ZIP64_EOCD_LOC_SIG: u32 = 0x0706_4B50;

pub(crate) const ZIP_METHOD_STORED: u16 = 0;
pub(crate) const ZIP_METHOD_DEFLATE: u16 = 8;
pub(crate) const ZIP_METHOD_ZSTD: u16 = 93;

/// Maximum number of entries admitted in a community `.zip` / `.rtz` texture pack.
pub const MAX_ZIP_PACK_ENTRIES: usize = 65_536;
/// Maximum central directory bytes read into memory (16 MiB).
pub const MAX_ZIP_PACK_CENTRAL_DIR_BYTES: usize = 16 * 1024 * 1024;
/// Maximum total declared/decompressed bytes across a single archive (4 GiB).
pub const MAX_ZIP_PACK_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Configurable bounds for [`ZipPackArchive`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZipPackLimits {
    pub max_entries: usize,
    pub max_entry_uncompressed_bytes: u64,
    pub max_total_uncompressed_bytes: u64,
    pub max_central_dir_bytes: usize,
}

impl Default for ZipPackLimits {
    fn default() -> Self {
        Self {
            max_entries: MAX_ZIP_PACK_ENTRIES,
            max_entry_uncompressed_bytes: MAX_OVERRIDE_FILE_BYTES,
            max_total_uncompressed_bytes: MAX_ZIP_PACK_TOTAL_BYTES,
            max_central_dir_bytes: MAX_ZIP_PACK_CENTRAL_DIR_BYTES,
        }
    }
}

/// Validated central-directory record for one member of a `.zip` / `.rtz` pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipPackEntry {
    /// Sanitized `/`-separated relative path (never starts with `/`, never contains `..`).
    pub name: String,
    pub is_dir: bool,
    pub compression_method: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
}

/// Indexed, lazily streamed `.zip` / `.rtz` archive backed by a file path.
#[derive(Clone, Debug)]
pub struct ZipPackArchive {
    path: PathBuf,
    limits: ZipPackLimits,
    entries: Vec<ZipPackEntry>,
}

impl PartialEq for ZipPackArchive {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.entries.len() == other.entries.len()
    }
}
impl Eq for ZipPackArchive {}

#[inline]
fn u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

#[inline]
fn u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

/// Validate and normalize a ZIP member path, rejecting all zip-slip traversal,
/// absolute paths, Windows drive prefixes, NUL bytes, and control characters.
pub(crate) fn sanitize_zip_member_path(raw: &str) -> Result<(String, bool), TexturePackError> {
    if raw.is_empty() {
        return Err(TexturePackError::ZipArchive(
            "archive contains an entry with an empty path".into(),
        ));
    }
    if raw.len() > 1024 {
        return Err(TexturePackError::ZipArchive(format!(
            "archive entry path length {} exceeds 1024-byte safety cap",
            raw.len()
        )));
    }
    if raw.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(TexturePackError::ZipArchive(format!(
            "archive entry path {raw:?} contains NUL or control character"
        )));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(TexturePackError::ZipArchive(format!(
            "archive entry path {raw:?} must be relative (leading slash rejected)"
        )));
    }
    let normalized = raw.replace('\\', "/");
    let is_dir = normalized.ends_with('/');
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(TexturePackError::ZipArchive(format!(
            "archive entry path {raw:?} has no valid components"
        )));
    }
    let mut clean_parts = Vec::new();
    for (idx, comp) in trimmed.split('/').enumerate() {
        if comp.is_empty() {
            return Err(TexturePackError::ZipArchive(format!(
                "archive entry path {raw:?} contains empty path component"
            )));
        }
        if comp == "." || comp == ".." {
            return Err(TexturePackError::ZipArchive(format!(
                "zip-slip path traversal rejected in archive entry {raw:?}"
            )));
        }
        if idx == 0 && comp.contains(':') {
            return Err(TexturePackError::ZipArchive(format!(
                "Windows drive/device prefix rejected in archive entry {raw:?}"
            )));
        }
        clean_parts.push(comp);
    }
    Ok((clean_parts.join("/"), is_dir))
}

impl ZipPackArchive {
    /// Open and index a `.zip` / `.rtz` archive by reading only its EOCD and
    /// Central Directory, enforcing all safety caps and path-traversal checks.
    pub fn open(path: &Path, limits: ZipPackLimits) -> Result<Self, TexturePackError> {
        let mut file = File::open(path).map_err(|source| TexturePackError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let file_len = file
            .metadata()
            .map_err(|source| TexturePackError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .len();
        if file_len < 22 {
            return Err(TexturePackError::ZipArchive(format!(
                "{} is too small ({file_len} bytes) to be a valid ZIP archive",
                path.display()
            )));
        }

        // Locate EOCD within the last min(file_len, 65535 + 22) bytes.
        let tail_len = file_len.min(65_557) as usize;
        let tail_start = file_len - tail_len as u64;
        file.seek(SeekFrom::Start(tail_start))
            .map_err(|source| TexturePackError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        let mut tail = vec![0u8; tail_len];
        file.read_exact(&mut tail)
            .map_err(|source| TexturePackError::Io {
                path: path.to_path_buf(),
                source,
            })?;

        let mut eocd_rel: Option<usize> = None;
        for pos in (0..=tail_len - 22).rev() {
            if u32_le(&tail, pos) == ZIP_EOCD_SIG {
                let comment_len = u16_le(&tail, pos + 20) as usize;
                if pos + 22 + comment_len == tail_len {
                    eocd_rel = Some(pos);
                    break;
                }
            }
        }
        let eocd_rel = eocd_rel.ok_or_else(|| {
            TexturePackError::ZipArchive(format!(
                "missing or truncated ZIP End of Central Directory in {}",
                path.display()
            ))
        })?;
        let eocd_abs = tail_start + eocd_rel as u64;

        let disk_no = u16_le(&tail, eocd_rel + 4);
        let cd_disk = u16_le(&tail, eocd_rel + 6);
        let raw_entries_disk = u16_le(&tail, eocd_rel + 8) as u64;
        let raw_entries_total = u16_le(&tail, eocd_rel + 10) as u64;
        let raw_cd_size = u32_le(&tail, eocd_rel + 12) as u64;
        let raw_cd_offset = u32_le(&tail, eocd_rel + 16) as u64;

        let (entry_count, cd_size, cd_offset) = if raw_entries_total == 0xFFFF
            || raw_cd_size == 0xFFFF_FFFF
            || raw_cd_offset == 0xFFFF_FFFF
            || disk_no == 0xFFFF
            || cd_disk == 0xFFFF
        {
            read_zip64_eocd(&mut file, path, eocd_abs)?
        } else {
            if disk_no != 0 || cd_disk != 0 || raw_entries_disk != raw_entries_total {
                return Err(TexturePackError::ZipArchive(
                    "multi-disk ZIP archives are not supported".into(),
                ));
            }
            (raw_entries_total, raw_cd_size, raw_cd_offset)
        };

        if entry_count as usize > limits.max_entries {
            return Err(TexturePackError::ZipArchive(format!(
                "archive entry count {entry_count} exceeds safety cap {}",
                limits.max_entries
            )));
        }
        if cd_size as usize > limits.max_central_dir_bytes {
            return Err(TexturePackError::ZipArchive(format!(
                "archive central directory size {cd_size} exceeds safety cap {}",
                limits.max_central_dir_bytes
            )));
        }
        let cd_end = cd_offset
            .checked_add(cd_size)
            .ok_or_else(|| TexturePackError::ZipArchive("central directory range overflow".into()))?;
        if cd_end > eocd_abs {
            return Err(TexturePackError::ZipArchive(
                "central directory extends past EOCD".into(),
            ));
        }

        file.seek(SeekFrom::Start(cd_offset))
            .map_err(|source| TexturePackError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        let mut cd_buf = vec![0u8; cd_size as usize];
        file.read_exact(&mut cd_buf)
            .map_err(|source| TexturePackError::Io {
                path: path.to_path_buf(),
                source,
            })?;

        let mut entries = Vec::with_capacity(entry_count as usize);
        let mut cursor = 0usize;
        let mut total_uncompressed = 0u64;

        for _ in 0..entry_count {
            if cursor + 46 > cd_buf.len() {
                return Err(TexturePackError::ZipArchive(
                    "truncated central directory header".into(),
                ));
            }
            if u32_le(&cd_buf, cursor) != ZIP_CDH_SIG {
                return Err(TexturePackError::ZipArchive(
                    "invalid central directory record signature".into(),
                ));
            }
            let version_made_by = u16_le(&cd_buf, cursor + 4);
            let flags = u16_le(&cd_buf, cursor + 8);
            let method = u16_le(&cd_buf, cursor + 10);
            let crc32 = u32_le(&cd_buf, cursor + 16);
            let mut comp_size = u32_le(&cd_buf, cursor + 20) as u64;
            let mut uncomp_size = u32_le(&cd_buf, cursor + 24) as u64;
            let name_len = u16_le(&cd_buf, cursor + 28) as usize;
            let extra_len = u16_le(&cd_buf, cursor + 30) as usize;
            let comment_len = u16_le(&cd_buf, cursor + 32) as usize;
            let external_attrs = u32_le(&cd_buf, cursor + 38);
            let mut lfh_offset = u32_le(&cd_buf, cursor + 42) as u64;

            let name_start = cursor + 46;
            let extra_start = name_start + name_len;
            let comment_start = extra_start + extra_len;
            let next = comment_start + comment_len;
            if next > cd_buf.len() {
                return Err(TexturePackError::ZipArchive(
                    "truncated central directory variable fields".into(),
                ));
            }

            let raw_name = std::str::from_utf8(&cd_buf[name_start..extra_start]).map_err(|_| {
                TexturePackError::ZipArchive("archive entry name is not valid UTF-8".into())
            })?;
            let (name, is_dir) = sanitize_zip_member_path(raw_name)?;

            // Reject encrypted entries.
            if (flags & 0x0001) != 0 {
                return Err(TexturePackError::ZipArchive(format!(
                    "encrypted archive entry {name:?} is not supported"
                )));
            }

            // Reject Unix symlinks (host OS 3 = Unix, S_IFLNK = 0o120000).
            if (version_made_by >> 8) == 3 {
                let unix_mode = (external_attrs >> 16) & 0o170_000;
                if unix_mode == 0o120_000 {
                    return Err(TexturePackError::ZipArchive(format!(
                        "symlink archive entry {name:?} is not allowed"
                    )));
                }
            }

            // Parse ZIP64 extra field (header ID 0x0001) if any 32-bit field is sentinel.
            if comp_size == 0xFFFF_FFFF
                || uncomp_size == 0xFFFF_FFFF
                || lfh_offset == 0xFFFF_FFFF
            {
                apply_zip64_extra(
                    &cd_buf[extra_start..comment_start],
                    &mut uncomp_size,
                    &mut comp_size,
                    &mut lfh_offset,
                )?;
            }

            if !is_dir {
                if !matches!(method, ZIP_METHOD_STORED | ZIP_METHOD_DEFLATE | ZIP_METHOD_ZSTD) {
                    return Err(TexturePackError::ZipArchive(format!(
                        "archive entry {name:?} uses unsupported compression method {method} (supported: Stored=0, Deflate=8, Zstd=93)"
                    )));
                }
                total_uncompressed = total_uncompressed
                    .checked_add(uncomp_size)
                    .ok_or_else(|| {
                        TexturePackError::ZipArchive(
                            "archive total decompressed size overflow".into(),
                        )
                    })?;
                if total_uncompressed > limits.max_total_uncompressed_bytes {
                    return Err(TexturePackError::ZipArchive(format!(
                        "archive total decompressed size {total_uncompressed} exceeds {} byte cap",
                        limits.max_total_uncompressed_bytes
                    )));
                }
            }

            if lfh_offset >= cd_offset {
                return Err(TexturePackError::ZipArchive(format!(
                    "archive entry {name:?} local header offset {lfh_offset} out of bounds"
                )));
            }

            entries.push(ZipPackEntry {
                name,
                is_dir,
                compression_method: method,
                crc32,
                compressed_size: comp_size,
                uncompressed_size: uncomp_size,
                local_header_offset: lfh_offset,
            });
            cursor = next;
        }

        Ok(Self {
            path: path.to_path_buf(),
            limits,
            entries,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn entries(&self) -> &[ZipPackEntry] {
        &self.entries
    }

    /// Open a reusable file handle for batched prefix reads during staging.
    pub(crate) fn open_file_handle(&self) -> Result<File, TexturePackError> {
        File::open(&self.path).map_err(|source| TexturePackError::Io {
            path: self.path.clone(),
            source,
        })
    }

    /// Read at most `max_bytes` decompressed prefix bytes of entry `index` for
    /// fast header preflighting during staging without inflating full textures.
    pub fn read_entry_prefix(
        &self,
        index: usize,
        max_bytes: usize,
    ) -> Result<Vec<u8>, TexturePackError> {
        let mut file = self.open_file_handle()?;
        self.read_entry_prefix_with_file(&mut file, index, max_bytes)
    }

    pub(crate) fn read_entry_prefix_with_file(
        &self,
        file: &mut File,
        index: usize,
        max_bytes: usize,
    ) -> Result<Vec<u8>, TexturePackError> {
        let entry = self.entries.get(index).ok_or_else(|| {
            TexturePackError::ZipArchive(format!("archive entry index {index} out of bounds"))
        })?;
        if entry.uncompressed_size > self.limits.max_entry_uncompressed_bytes {
            return Err(TexturePackError::ZipArchive(format!(
                "archive entry {:?} decompressed size {} exceeds {} byte cap",
                entry.name, entry.uncompressed_size, self.limits.max_entry_uncompressed_bytes
            )));
        }
        self.seek_file_to_entry_data(file, entry)?;
        let cap = (max_bytes as u64).min(entry.uncompressed_size) as usize;
        let mut out = Vec::with_capacity(cap);
        match entry.compression_method {
            ZIP_METHOD_STORED => {
                file.take(cap as u64)
                    .read_to_end(&mut out)
                    .map_err(|source| TexturePackError::Io {
                        path: self.path.clone(),
                        source,
                    })?;
            }
            ZIP_METHOD_DEFLATE => {
                let comp_stream = file.take(entry.compressed_size);
                let mut decoder = DeflateDecoder::new(comp_stream).take(cap as u64);
                decoder.read_to_end(&mut out).map_err(|e| {
                    TexturePackError::ZipArchive(format!(
                        "deflate header read failed for {:?}: {e}",
                        entry.name
                    ))
                })?;
            }
            ZIP_METHOD_ZSTD => {
                let comp_stream = file.take(entry.compressed_size);
                out = decode_zstd_prefix(
                    comp_stream,
                    cap,
                    self.limits.max_entry_uncompressed_bytes,
                )?;
            }
            other => {
                return Err(TexturePackError::ZipArchive(format!(
                    "unsupported compression method {other} for {:?}",
                    entry.name
                )));
            }
        }
        Ok(out)
    }

    /// Lazily decompress and CRC-32-verify all bytes of entry `index`, enforcing
    /// exact size and cap limits.
    pub fn read_entry_bytes(&self, index: usize) -> Result<Vec<u8>, TexturePackError> {
        let entry = self.entries.get(index).ok_or_else(|| {
            TexturePackError::ZipArchive(format!("archive entry index {index} out of bounds"))
        })?;
        if entry.uncompressed_size > self.limits.max_entry_uncompressed_bytes {
            return Err(TexturePackError::ZipArchive(format!(
                "archive entry {:?} decompressed size {} exceeds {} byte cap",
                entry.name, entry.uncompressed_size, self.limits.max_entry_uncompressed_bytes
            )));
        }
        let mut file = self.open_file_handle()?;
        self.seek_file_to_entry_data(&mut file, entry)?;
        let limit = entry.uncompressed_size;
        let out = match entry.compression_method {
            ZIP_METHOD_STORED => {
                if entry.compressed_size != entry.uncompressed_size {
                    return Err(TexturePackError::ZipArchive(format!(
                        "stored entry {:?} compressed_size {} != uncompressed_size {}",
                        entry.name, entry.compressed_size, entry.uncompressed_size
                    )));
                }
                let mut buf = Vec::with_capacity(limit.min(8 * 1024 * 1024) as usize);
                file.take(limit)
                    .read_to_end(&mut buf)
                    .map_err(|source| TexturePackError::Io {
                        path: self.path.clone(),
                        source,
                    })?;
                buf
            }
            ZIP_METHOD_DEFLATE => {
                let comp_stream = file.take(entry.compressed_size);
                let mut decoder = DeflateDecoder::new(comp_stream).take(limit.saturating_add(1));
                let mut buf = Vec::with_capacity(limit.min(8 * 1024 * 1024) as usize);
                decoder.read_to_end(&mut buf).map_err(|e| {
                    TexturePackError::ZipArchive(format!(
                        "deflate decompression failed for {:?}: {e}",
                        entry.name
                    ))
                })?;
                buf
            }
            ZIP_METHOD_ZSTD => {
                let comp_stream = file.take(entry.compressed_size);
                decode_zstd_to_vec(comp_stream, limit)?
            }
            other => {
                return Err(TexturePackError::ZipArchive(format!(
                    "unsupported compression method {other} for {:?}",
                    entry.name
                )));
            }
        };

        if out.len() as u64 != limit {
            return Err(TexturePackError::ZipArchive(format!(
                "archive entry {:?} decompressed to {} bytes (declared {limit})",
                entry.name,
                out.len()
            )));
        }
        let mut crc = Crc32Hasher::new();
        crc.update(&out);
        let actual_crc = crc.finalize();
        if actual_crc != entry.crc32 {
            return Err(TexturePackError::ZipArchive(format!(
                "CRC-32 mismatch in archive entry {:?} (expected {:#010x}, got {actual_crc:#010x})",
                entry.name, entry.crc32
            )));
        }
        Ok(out)
    }

    fn seek_file_to_entry_data(
        &self,
        file: &mut File,
        entry: &ZipPackEntry,
    ) -> Result<(), TexturePackError> {
        file.seek(SeekFrom::Start(entry.local_header_offset))
            .map_err(|source| TexturePackError::Io {
                path: self.path.clone(),
                source,
            })?;
        let mut lfh = [0u8; 30];
        file.read_exact(&mut lfh)
            .map_err(|source| TexturePackError::Io {
                path: self.path.clone(),
                source,
            })?;
        if u32_le(&lfh, 0) != ZIP_LFH_SIG {
            return Err(TexturePackError::ZipArchive(format!(
                "invalid local file header signature for {:?}",
                entry.name
            )));
        }
        let name_len = u16_le(&lfh, 26) as u64;
        let extra_len = u16_le(&lfh, 28) as u64;
        let data_offset = entry
            .local_header_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(name_len))
            .and_then(|v| v.checked_add(extra_len))
            .ok_or_else(|| {
                TexturePackError::ZipArchive("local header data offset overflow".into())
            })?;
        file.seek(SeekFrom::Start(data_offset))
            .map_err(|source| TexturePackError::Io {
                path: self.path.clone(),
                source,
            })?;
        Ok(())
    }
}

fn read_zip64_eocd(
    file: &mut File,
    path: &Path,
    eocd_abs: u64,
) -> Result<(u64, u64, u64), TexturePackError> {
    if eocd_abs < 20 {
        return Err(TexturePackError::ZipArchive(
            "truncated ZIP64 EOCD locator".into(),
        ));
    }
    file.seek(SeekFrom::Start(eocd_abs - 20))
        .map_err(|source| TexturePackError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut loc = [0u8; 20];
    file.read_exact(&mut loc)
        .map_err(|source| TexturePackError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if u32_le(&loc, 0) != ZIP64_EOCD_LOC_SIG {
        return Err(TexturePackError::ZipArchive(
            "missing ZIP64 EOCD locator signature".into(),
        ));
    }
    let z64_disk = u32_le(&loc, 4);
    let z64_offset = u64_le(&loc, 8);
    let total_disks = u32_le(&loc, 16);
    if z64_disk != 0 || total_disks > 1 {
        return Err(TexturePackError::ZipArchive(
            "multi-disk ZIP64 archives are not supported".into(),
        ));
    }
    file.seek(SeekFrom::Start(z64_offset))
        .map_err(|source| TexturePackError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut rec = [0u8; 56];
    file.read_exact(&mut rec)
        .map_err(|source| TexturePackError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if u32_le(&rec, 0) != ZIP64_EOCD_SIG {
        return Err(TexturePackError::ZipArchive(
            "invalid ZIP64 EOCD record signature".into(),
        ));
    }
    let entries_disk = u64_le(&rec, 24);
    let entries_total = u64_le(&rec, 32);
    if entries_disk != entries_total {
        return Err(TexturePackError::ZipArchive(
            "multi-disk ZIP64 entry counts mismatch".into(),
        ));
    }
    let cd_size = u64_le(&rec, 40);
    let cd_offset = u64_le(&rec, 48);
    Ok((entries_total, cd_size, cd_offset))
}

fn apply_zip64_extra(
    extra: &[u8],
    uncomp_size: &mut u64,
    comp_size: &mut u64,
    lfh_offset: &mut u64,
) -> Result<(), TexturePackError> {
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let id = u16_le(extra, pos);
        let len = u16_le(extra, pos + 2) as usize;
        let start = pos + 4;
        let end = start + len;
        if end > extra.len() {
            break;
        }
        if id == 0x0001 {
            let mut c = start;
            if *uncomp_size == 0xFFFF_FFFF {
                if c + 8 > end {
                    return Err(TexturePackError::ZipArchive(
                        "truncated ZIP64 uncompressed size".into(),
                    ));
                }
                *uncomp_size = u64_le(extra, c);
                c += 8;
            }
            if *comp_size == 0xFFFF_FFFF {
                if c + 8 > end {
                    return Err(TexturePackError::ZipArchive(
                        "truncated ZIP64 compressed size".into(),
                    ));
                }
                *comp_size = u64_le(extra, c);
                c += 8;
            }
            if *lfh_offset == 0xFFFF_FFFF {
                if c + 8 > end {
                    return Err(TexturePackError::ZipArchive(
                        "truncated ZIP64 local header offset".into(),
                    ));
                }
                *lfh_offset = u64_le(extra, c);
            }
            return Ok(());
        }
        pos = end;
    }
    Err(TexturePackError::ZipArchive(
        "missing ZIP64 extra field for 64-bit archive entry".into(),
    ))
}

/// Return `true` when `path` is a readable `.zip` archive containing an N64 ROM
/// file (`.z64`, `.n64`, or `.v64`), so drag-and-drop never hijacks zipped ROMs
/// into texture-pack loading even while the Visuals drawer tab is open.
pub fn is_rom_zip_archive(path: &Path) -> bool {
    let Ok(archive) = ZipPackArchive::open(path, ZipPackLimits::default()) else {
        return false;
    };
    archive.entries().iter().any(|entry| {
        if entry.is_dir {
            return false;
        }
        let lower = entry.name.to_ascii_lowercase();
        if lower.starts_with("__macosx/") {
            return false;
        }
        let file_name = lower.rsplit('/').next().unwrap_or(&lower);
        !file_name.starts_with('.')
            && (file_name.ends_with(".z64")
                || file_name.ends_with(".n64")
                || file_name.ends_with(".v64"))
    })
}

/// Fast central-directory peek used by drag-and-drop routing to distinguish a
/// community texture pack `.zip` from a zipped N64 ROM or non-texture `.nrm` /
/// `mod.json` archive.
pub fn looks_like_texture_pack_zip(path: &Path) -> bool {
    let Ok(archive) = ZipPackArchive::open(path, ZipPackLimits::default()) else {
        return false;
    };
    let mut has_mod_json = false;
    let mut has_rt64_json = false;
    let mut has_texture_file = false;
    for entry in archive.entries() {
        if entry.is_dir {
            continue;
        }
        let lower = entry.name.to_ascii_lowercase();
        if lower.starts_with("__macosx/") {
            continue;
        }
        let file_name = lower.rsplit('/').next().unwrap_or(&lower);
        if file_name.starts_with('.') {
            continue;
        }
        if file_name.ends_with(".z64")
            || file_name.ends_with(".n64")
            || file_name.ends_with(".v64")
        {
            return false;
        }
        if file_name == "mod.json" {
            has_mod_json = true;
        } else if file_name == "rt64.json" {
            has_rt64_json = true;
        } else if file_name.ends_with(".png")
            || file_name.ends_with(".dds")
            || file_name.ends_with(".ktx2")
        {
            has_texture_file = true;
        }
    }
    if has_mod_json {
        has_rt64_json && has_texture_file
    } else {
        has_rt64_json || has_texture_file
    }
}

/// Minimal clean-room ZIP archive builder for synthetic tests (Stored=0, Deflate=8, or Zstd=93).
#[cfg(test)]
pub(crate) fn build_synthetic_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let typed: Vec<(&str, &[u8], u16)> = entries
        .iter()
        .map(|&(name, data, deflate)| {
            (
                name,
                data,
                if deflate {
                    ZIP_METHOD_DEFLATE
                } else {
                    ZIP_METHOD_STORED
                },
            )
        })
        .collect();
    build_synthetic_zip_with_methods(&typed)
}

#[cfg(test)]
pub(crate) fn build_synthetic_zip_with_methods(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
    let with_declared: Vec<(&str, &[u8], u16, Option<u64>)> = entries
        .iter()
        .map(|&(name, data, method)| (name, data, method, None))
        .collect();
    build_synthetic_zip_with_declared_sizes(&with_declared)
}

#[cfg(test)]
pub(crate) fn build_synthetic_zip_with_declared_sizes(
    entries: &[(&str, &[u8], u16, Option<u64>)],
) -> Vec<u8> {
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    let mut out = Vec::new();
    let mut cd = Vec::new();

    for &(name, data, method, declared_uncomp_override) in entries {
        let lfh_offset = out.len() as u32;
        let mut crc_hasher = Crc32Hasher::new();
        crc_hasher.update(data);
        let crc = crc_hasher.finalize();

        let payload: Vec<u8> = match method {
            ZIP_METHOD_DEFLATE => {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(data).unwrap();
                enc.finish().unwrap()
            }
            ZIP_METHOD_ZSTD => super::zstd_decode::encode_zstd_raw_frame_for_test(data),
            _ => data.to_vec(),
        };

        let declared_uncomp = declared_uncomp_override.unwrap_or(data.len() as u64);
        let (uncomp_32, z64_extra): (u32, Vec<u8>) = if declared_uncomp >= 0xFFFF_FFFF {
            let mut extra = Vec::with_capacity(12);
            extra.extend_from_slice(&0x0001u16.to_le_bytes());
            extra.extend_from_slice(&8u16.to_le_bytes());
            extra.extend_from_slice(&declared_uncomp.to_le_bytes());
            (0xFFFF_FFFF, extra)
        } else {
            (declared_uncomp as u32, Vec::new())
        };

        // Local File Header
        out.extend_from_slice(&ZIP_LFH_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&uncomp_32.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(z64_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&z64_extra);
        out.extend_from_slice(&payload);

        // Central Directory Header
        cd.extend_from_slice(&ZIP_CDH_SIG.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&0u16.to_le_bytes()); // flags
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
        cd.extend_from_slice(&0u16.to_le_bytes()); // mod date
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&uncomp_32.to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(z64_extra.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
        cd.extend_from_slice(&z64_extra);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // End of Central Directory
    let count = entries.len() as u16;
    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
